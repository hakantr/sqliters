//! SQLite 3.54.1 pragma.c. The registry is the reference build's generated pragma.h.
//! An unavailable host value or an unported handler remains explicitly unsupported.
use sqliters_vdbe::pf;
use crate::build::*;
use crate::build_tab::{sqlite3_column_expr, sqlite3_find_index, sqlite3_two_part_name};
use crate::consts::*;
use crate::schema::*;
use crate::sqliteint::*;
use crate::util::{sqlite3_dec_or_hex_to_i64, sqlite3_get_int32};
use sqliters_types::StorageClass;
use sqliters_vdbe::opcodes::*;
use sqliters_vdbe::vdbeaux::{COLNAME_NAME, P4, Vdbe};

#[path = "pragma_table.rs"]
mod table;

pub(super) struct PragmaName {
    name: &'static str,
    typ: u8,
    flags: u8,
    column: usize,
    n_column: usize,
    arg: u64,
}

/// Changes pragma.c makes while preparing (before sqlite3_step).
#[derive(Debug, Clone)]
pub enum PrepareEffect {
    Flags {
        flags: u64,
        reset_deferred: bool,
        reset_schema: bool,
    },
    AnalysisLimit(i32),
    CacheSize {
        i_db: usize,
        size: i32,
    },
    JournalSizeLimit {
        i_db: usize,
        limit: i64,
    },
    MmapSize { i_db: Option<usize>, limit: i64 },
    SecureDelete {
        i_db: Option<usize>,
        mode: u8,
    },
    Synchronous { i_db: usize, level: u8 },
    PageSize { i_db: usize, size: i32 },
    AutoVacuum { i_db: usize, mode: u8 },
    CacheSpill { i_db: usize, size: Option<i32>, enabled: bool },
    BusyTimeout(i32),
    WalAutocheckpoint(i32),
    LockingMode { i_db: Option<usize>, mode: u8 },
    TempStore(u8),
    TempStoreDirectory(String),
    Encoding(u8),
    WorkerThreads(i32),
    ShrinkMemory,
    LikeFunctions(bool),
    /// Phase 8 opt-in `PRAGMA x_*` runtime bitmask update (`sqliters_types::xflags`).
    XFlag { mask: u32, set: bool },
    /// Phase 8 opt-in `x-resource-governor` PRAGMA update (`0=max_vm_steps`, `1=timeout_ms`, `2=max_result_rows`).
    #[cfg(feature = "x-resource-governor")]
    QueryLimit { kind: u8, value: u64 },
    /// Phase 8 opt-in `x-reader-timeout` PRAGMA update (`0` = disabled).
    #[cfg(feature = "x-reader-timeout")]
    ReaderTimeoutMs(u64),
}

/// Names of the pragmas enabled in the C reference build, in pragma.h order.
pub fn pragma_names() -> impl Iterator<Item = &'static str> {
    table::PRAGMAS.iter().filter(|p| pragma_visible(p)).map(|p| p.name)
}

/// The pragmas that mkpragmatab.tcl lists under `IF: defined(SQLITE_DEBUG)`: they exist only
/// when `SQLITE_DEBUG` is on (`sqliters_types::debug_enabled()`).
const DEBUG_ONLY_PRAGMAS: [&str; 8] = [
    "parser_trace", "sql_trace", "stats", "vdbe_addoptrace", "vdbe_debug", "vdbe_eqp",
    "vdbe_listing", "vdbe_trace",
];

fn pragma_visible(p: &PragmaName) -> bool {
    use sqliters_types::omit;
    if !sqliters_types::debug_enabled() && DEBUG_ONLY_PRAGMAS.contains(&p.name) {
        return false;
    }
    if !omit::has_pragma() {
        return false;
    }
    // PRAGMA family gates matching `sqlite/tool/mkpragmatab.tcl` (`SQLITE_OMIT_*`).
    match p.name {
        "compile_options" if !omit::has_compileoption_diags() => return false,
        "integrity_check" | "quick_check" if !omit::has_integrity_check() => return false,
        "case_sensitive_like" if !omit::has_case_sensitive_like_pragma() => return false,
        "pragma_list" | "function_list" | "module_list"
            if !omit::has_introspection_pragmas() || !omit::has_schema_pragmas() =>
        {
            return false;
        }
        "module_list" if !omit::has_virtual_table() => return false,
        "wal_autocheckpoint" | "wal_checkpoint" if !omit::has_wal() => return false,
        "auto_vacuum" | "incremental_vacuum" if !omit::has_autovacuum() => return false,
        "foreign_key_check" | "foreign_key_list" if !omit::has_foreign_key() => return false,
        "schema_version" | "user_version" | "application_id" | "freelist_count"
        | "data_version"
            if !omit::has_schema_version_pragmas() =>
        {
            return false;
        }
        "table_info" | "table_xinfo" | "table_list" | "index_list" | "index_info"
        | "index_xinfo" | "database_list" | "collation_list"
            if !omit::has_schema_pragmas() =>
        {
            return false;
        }
        "cache_size" | "default_cache_size" | "page_size" | "synchronous" | "journal_mode"
        | "journal_size_limit" | "locking_mode" | "max_page_count" | "mmap_size" | "page_count"
        | "temp_store" | "temp_store_directory" | "secure_delete" | "busy_timeout"
        | "cache_spill"
            if !omit::has_pager_pragmas() =>
        {
            return false;
        }
        _ if p.typ == 4 && !omit::has_flag_pragmas() => return false,
        _ => {}
    }
    true
}

/// Phase 8 opt-in `PRAGMA x_*` dispatcher. All arms are gated behind their respective
/// default-off `x-*` Cargo feature so default/C-parity builds behave identically to C SQLite.
#[allow(unused_variables)]
fn handle_x_pragma(p: &mut Parse, i_db: i32, name: &str, right: Option<&str>) -> bool {
    #[allow(dead_code)]
    fn parse_x_bool(s: &str) -> Option<bool> {
        if s.eq_ignore_ascii_case("1")
            || s.eq_ignore_ascii_case("on")
            || s.eq_ignore_ascii_case("true")
            || s.eq_ignore_ascii_case("yes")
        {
            Some(true)
        } else if s.eq_ignore_ascii_case("0")
            || s.eq_ignore_ascii_case("off")
            || s.eq_ignore_ascii_case("false")
            || s.eq_ignore_ascii_case("no")
        {
            Some(false)
        } else {
            None
        }
    }

    #[allow(dead_code)]
    fn handle_x_bool_flag(p: &mut Parse, col_name: &str, mask: u32, right: Option<&str>) {
        if let Some(val) = right {
            if let Some(set) = parse_x_bool(val) {
                p.db.host.note_pragma_effect(PrepareEffect::XFlag { mask, set });
            }
        } else {
            let cur = i32::from((p.db.x_flags & mask) != 0);
            p.v.set_num_cols(1);
            p.v.set_col_name(0, COLNAME_NAME, Some(col_name));
            row(p, vec![PragmaCell::Int(cur)]);
        }
    }

    #[cfg(feature = "x-default-immediate")]
    if name.eq_ignore_ascii_case("x_default_tx") {
        let mask = sqliters_types::xflags::XFLAG_DEFAULT_IMMEDIATE;
        if let Some(val) = right {
            let set = if val.eq_ignore_ascii_case("immediate") {
                Some(true)
            } else if val.eq_ignore_ascii_case("deferred") {
                Some(false)
            } else {
                parse_x_bool(val)
            };
            if let Some(set) = set {
                p.db.host.note_pragma_effect(PrepareEffect::XFlag { mask, set });
            } else {
                p.error_msg("invalid x_default_tx mode: expected DEFERRED or IMMEDIATE");
            }
        } else {
            let cur = if (p.db.x_flags & mask) != 0 { "immediate" } else { "deferred" };
            p.v.set_num_cols(1);
            p.v.set_col_name(0, COLNAME_NAME, Some("x_default_tx"));
            row(p, vec![PragmaCell::Text(cur.to_owned())]);
        }
        return true;
    }

    #[cfg(feature = "x-detailed-fk-errors")]
    if name.eq_ignore_ascii_case("x_detailed_errors") {
        handle_x_bool_flag(
            p,
            "x_detailed_errors",
            sqliters_types::xflags::XFLAG_DETAILED_ERRORS,
            right,
        );
        return true;
    }

    #[cfg(feature = "x-pk-not-null")]
    if name.eq_ignore_ascii_case("x_strict_pk") {
        handle_x_bool_flag(
            p,
            "x_strict_pk",
            sqliters_types::xflags::XFLAG_STRICT_PK,
            right,
        );
        return true;
    }

    #[cfg(feature = "x-strict-fk-ddl")]
    if name.eq_ignore_ascii_case("x_strict_fk_ddl") {
        handle_x_bool_flag(
            p,
            "x_strict_fk_ddl",
            sqliters_types::xflags::XFLAG_STRICT_FK_DDL,
            right,
        );
        return true;
    }

    #[cfg(feature = "x-json-strict-keys")]
    if name.eq_ignore_ascii_case("x_json_strict_keys") {
        handle_x_bool_flag(
            p,
            "x_json_strict_keys",
            sqliters_types::xflags::XFLAG_JSON_STRICT_KEYS,
            right,
        );
        return true;
    }

    #[cfg(feature = "x-unicode")]
    if name.eq_ignore_ascii_case("x_unicode_like") {
        handle_x_bool_flag(
            p,
            "x_unicode_like",
            sqliters_types::xflags::XFLAG_UNICODE_LIKE,
            right,
        );
        return true;
    }

    #[cfg(feature = "x-strict-generated-no-subtype")]
    if name.eq_ignore_ascii_case("x_strict_generated_no_subtype") {
        handle_x_bool_flag(
            p,
            "x_strict_generated_no_subtype",
            sqliters_types::xflags::XFLAG_STRICT_GEN_NO_SUBTYPE,
            right,
        );
        return true;
    }

    #[cfg(feature = "x-rich-alter-table")]
    if name.eq_ignore_ascii_case("x_rich_alter_table") {
        handle_x_bool_flag(
            p,
            "x_rich_alter_table",
            sqliters_types::xflags::XFLAG_RICH_ALTER_TABLE,
            right,
        );
        return true;
    }

    #[cfg(feature = "x-deferred-unique")]
    if name.eq_ignore_ascii_case("x_deferred_unique") {
        handle_x_bool_flag(
            p,
            "x_deferred_unique",
            sqliters_types::xflags::XFLAG_DEFERRED_UNIQUE,
            right,
        );
        return true;
    }

    #[cfg(feature = "x-default-strict")]
    if name.eq_ignore_ascii_case("x_strict_tables") {
        handle_x_bool_flag(
            p,
            "x_strict_tables",
            sqliters_types::xflags::XFLAG_DEFAULT_STRICT,
            right,
        );
        return true;
    }

    #[cfg(feature = "x-sql-qualify")]
    if name.eq_ignore_ascii_case("x_sql_qualify") {
        handle_x_bool_flag(
            p,
            "x_sql_qualify",
            sqliters_types::xflags::XFLAG_SQL_QUALIFY,
            right,
        );
        return true;
    }

    #[cfg(feature = "x-resource-governor")]
    if name.eq_ignore_ascii_case("x_max_vm_steps")
        || name.eq_ignore_ascii_case("x_query_timeout_ms")
        || name.eq_ignore_ascii_case("x_max_result_rows")
    {
        let (kind, col_name, cur) = if name.eq_ignore_ascii_case("x_max_vm_steps") {
            (0u8, "x_max_vm_steps", p.db.x_max_vm_steps)
        } else if name.eq_ignore_ascii_case("x_query_timeout_ms") {
            (1u8, "x_query_timeout_ms", p.db.x_query_timeout_ms)
        } else {
            (2u8, "x_max_result_rows", p.db.x_max_result_rows)
        };
        if let Some(val) = right {
            let parsed = val.trim().parse::<i64>().unwrap_or(0).max(0) as u64;
            p.db.host
                .note_pragma_effect(PrepareEffect::QueryLimit { kind, value: parsed });
        } else {
            p.v.set_num_cols(1);
            p.v.set_col_name(0, COLNAME_NAME, Some(col_name));
            p.v.add_op3(OP_Int64, cur as i32, 1, (cur >> 32) as i32);
            p.v.add_op2(OP_ResultRow, 1, 1);
        }
        return true;
    }

    #[cfg(feature = "x-reader-timeout")]
    if name.eq_ignore_ascii_case("x_reader_timeout_ms") {
        if let Some(val) = right {
            let parsed = val.trim().parse::<i64>().unwrap_or(0).max(0) as u64;
            p.db.host
                .note_pragma_effect(PrepareEffect::ReaderTimeoutMs(parsed));
        } else {
            p.v.set_num_cols(1);
            p.v.set_col_name(0, COLNAME_NAME, Some("x_reader_timeout_ms"));
            let ms = p.db.x_reader_timeout_ms;
            p.v.add_op3(OP_Int64, ms as i32, 1, (ms >> 32) as i32);
            p.v.add_op2(OP_ResultRow, 1, 1);
        }
        return true;
    }

    #[cfg(feature = "x-integrity-check-fk")]
    if name.eq_ignore_ascii_case("x_full_integrity_check") {
        sqlite3_read_schema(p);
        p.v.set_num_cols(1);
        p.v.set_col_name(0, COLNAME_NAME, Some("x_full_integrity_check"));
        integrity_check_impl(p, "integrity_check", i_db, false, right, None, true);
        return true;
    }

    false
}

pub fn flag_mask(name: &str) -> Option<u64> {
    locate(name).filter(|p| p.typ == 4).map(|p| p.arg)
}

pub fn flag_masks() -> impl Iterator<Item = u64> {
    table::PRAGMAS.iter().filter(|p| p.typ == 4 && pragma_visible(p)).map(|p| p.arg)
}

/// PRAGMAs whose complete program is a frozen integer row or an empty result.
pub fn prepare_constant(name: &str) -> bool {
    flag_mask(name).is_some()
        || [
            "analysis_limit",
            "cache_size",
            "journal_size_limit",
            "secure_delete",
            "synchronous",
            "page_size",
            "auto_vacuum",
            "cache_spill",
            "busy_timeout",
            "wal_autocheckpoint",
            "locking_mode",
            "temp_store",
            "temp_store_directory",
            "encoding",
            "threads",
            "shrink_memory",
            "soft_heap_limit",
            "hard_heap_limit",
        ]
        .iter()
        .any(|n| name.eq_ignore_ascii_case(n))
}

fn locate(name: &str) -> Option<&'static PragmaName> {
    table::PRAGMAS
        .binary_search_by(|p| p.name.cmp(&name.to_ascii_lowercase()))
        .ok()
        .map(|i| &table::PRAGMAS[i])
        .filter(|p| pragma_visible(p))
}

/// pragma.c:2716–2722, then sqlite3_limit's reference-build hard limit.
pub fn worker_threads_setting(value: &str) -> Option<i32> {
    let (n, rc) = sqlite3_dec_or_hex_to_i64(value);
    (rc == 0 && n >= 0).then(|| ((n & 0x7fff_ffff) as i32).min(SQLITE_MAX_WORKER_THREADS))
}

fn columns(p: &mut Parse, pragma: &PragmaName) {
    p.v.set_num_cols(pragma.n_column.max(1) as i32);
    if pragma.n_column == 0 {
        p.v.set_col_name(0, COLNAME_NAME, Some(pragma.name));
    } else {
        for i in 0..pragma.n_column {
            p.v.set_col_name(
                i as i32,
                COLNAME_NAME,
                Some(table::COLUMN_NAMES[pragma.column + i]),
            );
        }
    }
}

fn return_int(p: &mut Parse, n: i64) {
    p.v.add_int64(1, n);
    p.v.add_op2(OP_ResultRow, 1, 1);
}

/// sqlite3VdbeMultiLoad: integers use OP_Integer, strings use OP_String8/OP_Null.
fn row(p: &mut Parse, values: Vec<PragmaCell>) {
    for (i, value) in values.iter().enumerate() {
        match value {
            PragmaCell::Int(n) => {
                p.v.add_op2(OP_Integer, *n, i as i32 + 1);
            }
            PragmaCell::Text(s) => {
                p.v.load_string(i as i32 + 1, s);
            }
            PragmaCell::Null => {
                p.v.add_op2(OP_Null, 0, i as i32 + 1);
            }
        }
    }
    p.v.add_op2(OP_ResultRow, 1, values.len() as i32);
}

enum PragmaCell {
    Int(i32),
    Text(String),
    Null,
}
impl From<i32> for PragmaCell {
    fn from(v: i32) -> Self {
        Self::Int(v)
    }
}
impl From<String> for PragmaCell {
    fn from(v: String) -> Self {
        Self::Text(v)
    }
}
impl From<&str> for PragmaCell {
    fn from(v: &str) -> Self {
        Self::Text(v.to_owned())
    }
}
impl From<Option<String>> for PragmaCell {
    fn from(v: Option<String>) -> Self {
        v.map_or(Self::Null, Self::Text)
    }
}

fn host_int(p: &mut Parse, i_db: i32, name: &str) -> Option<i64> {
    let v = p.db.host.pragma_int(i_db as usize, name);
    if v.is_none() {
        p.not_supported("PRAGMA host state (V6b)");
    }
    v
}

/// sqlite3GetBoolean, pragma.c:73–102. Negative numbers use the default.
pub fn get_boolean(z: &str, default: bool) -> bool {
    get_safety_level(z, true, u8::from(default)) != 0
}

/// pragma.c:getSafetyLevel. SYNCHRONOUS handles numeric values separately.
pub fn get_safety_level(z: &str, omit_full: bool, default: u8) -> u8 {
    if z.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        return u8::from(sqlite3_get_int32(z).unwrap_or(0) != 0);
    }
    match z.to_ascii_lowercase().as_str() {
        "on" | "yes" | "true" => 1,
        "no" | "off" | "false" => 0,
        "full" if !omit_full => 2,
        "extra" if !omit_full => 3,
        _ => default,
    }
}

/// pragma.c:125–132: words are exact; other strings use sqlite3Atoi.
pub fn get_auto_vacuum(z: &str) -> u8 {
    if z.eq_ignore_ascii_case("none") { 0 }
    else if z.eq_ignore_ascii_case("full") { 1 }
    else if z.eq_ignore_ascii_case("incremental") { 2 }
    else { match sqlite3_get_int32(z).unwrap_or(0) { 1 => 1, 2 => 2, _ => 0 } }
}

/// pragma.c:141–151: numeric values use only the first character.
pub fn get_temp_store(z: &str) -> u8 {
    match z.as_bytes().first() {
        Some(c @ b'0'..=b'2') => c - b'0',
        _ if z.eq_ignore_ascii_case("file") => 1,
        _ if z.eq_ignore_ascii_case("memory") => 2,
        _ => 0,
    }
}

/// `sqlite3_soft_heap_limit64(n)` (`malloc.c`): the process-wide limits live in the memory
/// budget (`sqliters_types::membudget`).
pub fn soft_heap_limit64(n: i64) -> i64 {
    sqliters_types::membudget::soft_heap_limit64(n)
}

/// `sqlite3_hard_heap_limit64(n)`.
pub fn hard_heap_limit64(n: i64) -> i64 {
    sqliters_types::membudget::hard_heap_limit64(n)
}

/// sqlite3DecOrHexToI64: strict decimal, or unsigned hex with at most 16 significant digits.
fn dec_or_hex(z: &str) -> Option<i64> {
    let (value, rc) = sqlite3_dec_or_hex_to_i64(z);
    (rc == 0).then_some(value)
}

/// The request sent by `PRAGMA max_page_count` to OP_MaxPgcnt. Zero queries the current limit.
#[doc(hidden)]
pub fn max_page_count_request(value: &str) -> u32 {
    dec_or_hex(value)
        .unwrap_or(0)
        .clamp(0, i64::from(sqliters_types::SQLITE_MAX_PGNO)) as u32
}

/// Matches a journal mode by its SQLite pragma prefix and returns its opcode value and name.
#[doc(hidden)]
pub fn resolve_journal_mode(value: &str) -> Option<(i32, &'static str)> {
    let modes: &[&str] = if sqliters_types::omit::has_wal() {
        &["delete", "persist", "off", "truncate", "memory", "wal"]
    } else {
        &["delete", "persist", "off", "truncate", "memory"]
    };
    modes.iter().copied().enumerate()
        .find(|(_, name)| {
            name.as_bytes().get(..value.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(value.as_bytes()))
        })
        .map(|(mode, name)| (mode as i32, name))
}

/// sqlite3Pragma, pragma.c:428. Every recognized but unported handler is rejected.
pub fn sqlite3_pragma(
    p: &mut Parse,
    first: &Token,
    second: &Token,
    value: Option<&Token>,
    minus: bool,
) {
    if !sqliters_types::omit::has_pragma() {
        p.error_msg("near \"PRAGMA\": syntax error");
        return;
    }
    crate::select::sqlite3_get_vdbe(p);
    p.v.run_only_once();
    p.n_mem = 2;
    let mut name_token = Token::default();
    let i_db = sqlite3_two_part_name(p, first, second, &mut name_token);
    if i_db < 0 {
        return;
    }
    if i_db == 1 && sqlite3_open_temp_database(p) != 0 {
        return;
    }
    let name = sqlite3_name_from_token(p, Some(&name_token)).unwrap_or_default();
    let right = if minus {
        // pragma.c:478 zRight = sqlite3MPrintf(db, "-%T", pValue); a TOOBIG result is NULL (no value)
        value.and_then(|t| {
            let tok = p.tok_str(t);
            p.vmprintf("-%T", &pf![tok]).map(|b| String::from_utf8_lossy(&b).into_owned())
        })
    } else {
        sqlite3_name_from_token(p, value)
    };
    let right = right.as_deref();
    // "zDb = pId2->n>0 ? pDb->zDbSName : 0; if( sqlite3AuthCheck(pParse, SQLITE_PRAGMA, zLeft,
    // zRight, zDb) ) goto pragma_out;"
    let z_db = (second.n > 0).then(|| p.db.a_db[i_db as usize].z_db_s_name.clone());
    if crate::auth::sqlite3_auth_check(p, crate::auth::SQLITE_PRAGMA, Some(&name), right, z_db.as_deref())
        != SQLITE_OK
    {
        return;
    }
    // pragma.c:484–504 -> main.c:4224: file_control returns SQLITE_ERROR when
    // the named btree is absent. EXPLAIN does not open an unopened temp btree.
    if !p.db.a_db[i_db as usize].has_bt {
        p.n_err += 1;
        p.rc = SQLITE_ERROR;
        return;
    }
    match p.db.host.pragma_file_control(i_db as usize, &name, right) {
        Ok(None) => {},
        Ok(Some(value)) => {
            p.v.set_num_cols(1);
            p.v.set_col_name(0, COLNAME_NAME, Some(&value));
            row(p, vec![value.into()]);
            return;
        }
        Err(error) => {
            p.z_err_msg = Some(error.message);
            p.n_err += 1;
            p.rc = error.extended_code;
            return;
        }
    }
    let Some(pragma) = locate(&name) else {
        let _ = handle_x_pragma(p, i_db, &name, right);
        return;
    };
    if pragma.flags & 1 != 0 {
        sqlite3_read_schema(p);
    }
    if pragma.flags & 2 == 0 && (pragma.flags & 4 == 0 || right.is_none()) {
        columns(p, pragma);
    }
    let z_db = if second.n > 0 {
        Some(p.db.a_db[i_db as usize].z_db_s_name.clone())
    } else {
        None
    };
    match pragma.typ {
        17 => {
            // pragmaFunclistLine emits sqlite3VdbeMultiLoad(v, 1, "sissii", ...).
            let Some(functions) = p.db.host.pragma_function_list() else {
                p.not_supported("PRAGMA function_list registry (V6b)");
                return;
            };
            p.n_mem = 6;
            for function in functions {
                let cells = function.into_iter().map(|value| match value {
                    sqliters_types::Value::Text(text) if !text.as_bytes().contains(&0) => {
                        Some(PragmaCell::Text(text))
                    }
                    sqliters_types::Value::Integer(n) => i32::try_from(n).ok().map(PragmaCell::Int),
                    _ => None,
                }).collect::<Option<Vec<_>>>();
                let Some(cells) = cells.filter(|cells| cells.len() == 6) else {
                    p.not_supported("PRAGMA function_list row (V6b)");
                    return;
                };
                row(p, cells);
            }
        }
        29 => {
            // pragma.c:1489–1497, Hash iteration order at prepare time.
            let Some(names) = p.db.host.pragma_module_names() else {
                p.not_supported("PRAGMA module_list registry (V6b)");
                return;
            };
            p.n_mem = 1;
            for name in names {
                row(p, vec![name.into()]);
            }
        }
        28 => {
            // pragma.c:951–987: conversion status is deliberately ignored.
            let request = right.map(|z| sqlite3_dec_or_hex_to_i64(z).0.max(0));
            if let Some(limit) = request {
                p.db.host.note_pragma_effect(PrepareEffect::MmapSize {
                    i_db: z_db.as_ref().map(|_| i_db as usize),
                    limit,
                });
            }
            let Some(result) = p.db.host.pragma_mmap_size(i_db as usize, request) else {
                p.not_supported("PRAGMA mmap_size file control (V6b)");
                return;
            };
            match result {
                Ok(Some(limit)) => return_int(p, limit),
                Ok(None) => {},
                Err(error) => {
                    p.n_err += 1;
                    p.rc = error.extended_code;
                }
            }
        }
        1 => {
            // PragTyp_ANALYSIS_LIMIT, pragma.c:2733
            let n = right
                .and_then(dec_or_hex)
                .filter(|n| *n >= 0)
                .map_or(p.db.n_analysis_limit, |n| (n & 0x7fff_ffff) as i32);
            if right.and_then(dec_or_hex).is_some_and(|n| n >= 0) {
                p.db.n_analysis_limit = n;
                p.db.host
                    .note_pragma_effect(PrepareEffect::AnalysisLimit(n));
            }
            return_int(p, i64::from(n));
        }
        2 => {
            // PragTyp_HEADER_VALUE, pragma.c:2330
            p.v.uses_btree(i_db, p.db.a_db[i_db as usize].sharable);
            if right.is_some() && pragma.flags & 8 == 0 {
                p.v.add_op2(OP_Transaction, i_db, 1);
                p.v.add_op3(
                    if pragma.arg == 1 && p.db.flags & SQLITE_Defensive != 0 {
                        OP_Noop
                    } else {
                        OP_SetCookie
                    },
                    i_db,
                    pragma.arg as i32,
                    sqlite3_get_int32(right.unwrap()).unwrap_or(0),
                );
                p.v.change_p5(1);
            } else {
                p.v.add_op2(OP_Transaction, i_db, 0);
                p.v.add_op3(OP_ReadCookie, i_db, 1, pragma.arg as i32);
                p.v.add_op2(OP_ResultRow, 1, 1);
                p.v.reusable();
            }
        }
        3 => {
            // pragma.c:802–845: prepare changes flags; the program writes meta[7].
            if let Some(z) = right {
                let mode = get_auto_vacuum(z);
                let Some(current) = host_int(p, i_db, "auto_vacuum") else { return; };
                let Some(fixed) = host_int(p, i_db, "auto_vacuum_fixed") else { return; };
                p.db.host.note_pragma_effect(PrepareEffect::AutoVacuum { i_db: i_db as usize, mode });
                if (fixed == 0 || (mode != 0) == (current != 0)) && mode != 0 {
                    let addr = p.v.current_addr();
                    p.v.add_op3(OP_Transaction, i_db, 1, 0);
                    p.v.add_op3(OP_ReadCookie, i_db, 1, 4);
                    p.v.add_op3(OP_If, 1, addr + 4, 0);
                    p.v.add_op3(OP_Halt, SQLITE_OK, OE_Abort, 0);
                    p.v.add_op3(OP_SetCookie, i_db, 7, i32::from(mode) - 1);
                    p.v.uses_btree(i_db, p.db.a_db[i_db as usize].sharable);
                }
            } else if let Some(n) = host_int(p, i_db, "auto_vacuum") { return_int(p, n); }
        }
        4 => {
            // PragTyp_FLAG, pragma.c:1158
            if right.is_none() {
                columns(p, pragma);
                return_int(p, i64::from(p.db.flags & pragma.arg != 0));
            } else {
                let z = right.unwrap();
                let mut mask = pragma.arg;
                if !p.db.auto_commit {
                    mask &= !SQLITE_ForeignKeys;
                }
                let mut reset_deferred = false;
                let mut reset_schema = false;
                if get_boolean(z, false) {
                    if mask & SQLITE_WriteSchema == 0 || p.db.flags & SQLITE_Defensive == 0 {
                        p.db.flags |= mask;
                    }
                } else {
                    p.db.flags &= !mask;
                    reset_deferred = mask == SQLITE_DeferFKs;
                    reset_schema =
                        mask & SQLITE_WriteSchema != 0 && z.eq_ignore_ascii_case("reset");
                }
                p.db.host.note_pragma_effect(PrepareEffect::Flags {
                    flags: p.db.flags,
                    reset_deferred,
                    reset_schema,
                });
                p.v.add_op0(OP_Expire);
            }
        }
        5 => {
            // pragma.c:2656–2662: an invalid integer leaves the handler unchanged.
            let value = right.and_then(sqlite3_get_int32).map(|n| n.max(0));
            if let Some(n) = value { p.db.host.note_pragma_effect(PrepareEffect::BusyTimeout(n)); }
            if let Some(n) = value.map(i64::from).or_else(|| host_int(p, i_db, "busy_timeout")) { return_int(p, n); }
        }
        6 => {
            // pragma.c:882–889: Schema.cache_size, changed during prepare.
            if let Some(z) = right {
                p.db.host.note_pragma_effect(PrepareEffect::CacheSize {
                    i_db: i_db as usize,
                    size: sqlite3_get_int32(z).unwrap_or(0),
                });
            } else if let Some(n) = host_int(p, i_db, "cache_size") {
                // TEMP's schema setting survives its Btree. A query must
                // leave the new Btree's independent cache at its own size.
                if i_db != 1 {
                    p.db.host.note_pragma_effect(PrepareEffect::CacheSize {
                        i_db: i_db as usize,
                        size: n as i32,
                    });
                }
                return_int(p, n);
            }
        }
        7 => {
            // pragma.c:917–933. This pragma does not read the schema.
            if let Some(z) = right {
                let size = sqlite3_get_int32(z);
                let enabled = get_boolean(z, size.unwrap_or(1) != 0);
                p.db.host.note_pragma_effect(PrepareEffect::CacheSpill { i_db: i_db as usize, size, enabled });
            } else if p.db.flags & SQLITE_CacheSpill == 0 {
                return_int(p, 0);
            } else if let Some(n) = host_int(p, i_db, "cache_spill") { return_int(p, n); }
        }
        8 => {
            if let Some(z) = right {
                p.db.host.note_pragma_effect(PrepareEffect::LikeFunctions(get_boolean(z, false)));
            }
        }
        13 => {
            // PragTyp_DEFAULT_CACHE_SIZE, pragma.c:553
            p.v.uses_btree(i_db, p.db.a_db[i_db as usize].sharable);
            if let Some(z) = right {
                let n = sqlite3_get_int32(z).unwrap_or(0);
                let n = if n == i32::MIN { i32::MAX } else { n.abs() };
                sqlite3_begin_write_operation(p, false, i_db);
                p.v.add_op3(OP_SetCookie, i_db, 3, n);
                p.db.host.note_pragma_effect(PrepareEffect::CacheSize {
                    i_db: i_db as usize,
                    size: n,
                });
            } else {
                p.n_mem += 2;
                let base = p.v.current_addr();
                for (op, a, b, c) in [
                    (OP_Transaction, i_db, 0, 0),
                    (OP_ReadCookie, i_db, 1, 3),
                    (OP_IfPos, 1, base + 8, 0),
                    (OP_Integer, 0, 2, 0),
                    (OP_Subtract, 1, 2, 1),
                    (OP_IfPos, 1, base + 8, 0),
                    (OP_Integer, -2000, 1, 0),
                    (OP_Noop, 0, 0, 0),
                    (OP_ResultRow, 1, 1, 0),
                ] {
                    p.v.add_op3(op, a, b, c);
                }
            }
        }
        14 => {
            // pragma.c:2321–2335; callback.c:181–188. Encoding setters
            // expire pending statements during prepare, even for the same value.
            // Do not change the encoding while any statement is active (trunk 340a9fa).
            if let Some(z) = right {
                if !p.db.encoding_fixed && p.db.n_vdbe_active == 0 {
                    let enc = match z.to_ascii_lowercase().as_str() {
                        "utf8" | "utf-8" => Some(1),
                        "utf16le" | "utf-16le" => Some(2),
                        "utf16be" | "utf-16be" => Some(3),
                        "utf16" | "utf-16" => Some(if cfg!(target_endian = "little") { 2 } else { 3 }),
                        _ => None,
                    };
                    if let Some(enc) = enc {
                        p.db.enc = enc;
                        p.db.host.note_pragma_effect(PrepareEffect::Encoding(enc));
                    } else { p.error_msgf("unsupported encoding: %s", &pf![z]); }
                }
            } else {
                sqlite3_read_schema(p);
                if p.n_err != 0 { return; }
                p.v.load_string(1, match p.db.enc { 2 => "UTF-16le", 3 => "UTF-16be", _ => "UTF-8" });
                p.v.add_op2(OP_ResultRow, 1, 1);
            }
        }
        9 => {
            // pragma.c:1456–1463: snapshot the live hash, without sorting names.
            let Some(names) = p.db.host.pragma_collations() else {
                p.not_supported("PRAGMA collation_list registry (V6b)");
                return;
            };
            p.n_mem = 2;
            for (i, name) in names.into_iter().enumerate() {
                row(p, vec![PragmaCell::Int(i as i32), name.into()]);
            }
        }
        10 => {
            // pragma.c:2379–2387: this constant list is explicitly reusable.
            p.n_mem = 1;
            for option in sqliters_types::compile_options() {
                row(p, vec![option.into()]);
            }
            p.v.reusable();
        }
        12 => {
            // pragma.c:1442–1453: names, membership and filenames freeze at prepare.
            p.n_mem = 3;
            for i in 0..p.db.a_db.len() {
                if !p.db.a_db[i].has_bt { continue; }
                let name = p.db.a_db[i].z_db_s_name.clone();
                let Some(filename) = p.db.host.pragma_text(i, "filename") else {
                    p.not_supported("PRAGMA database_list filename (V6b)");
                    return;
                };
                row(p, vec![PragmaCell::Int(i as i32), name.into(), filename.into()]);
            }
        }
        // PragTyp_LOCK_STATUS, pragma.c (SQLITE_DEBUG || SQLITE_TEST): the lock state of each
        // database file at prepare time ("closed" without a b-tree, "unknown" when the file
        // control SQLITE_FCNTL_LOCKSTATE is not answered)
        #[cfg(feature = "test-diagnostics")]
        44 => {
            p.n_mem = 2;
            for i in 0..p.db.a_db.len() {
                let name = p.db.a_db[i].z_db_s_name.clone();
                let z_state = if !p.db.a_db[i].has_bt {
                    "closed".to_owned()
                } else {
                    p.db.host.pragma_text(i, "lock_status").unwrap_or_else(|| "unknown".to_owned())
                };
                row(p, vec![name.into(), z_state.into()]);
            }
        }
        // PragTyp_STATS, pragma.c:1363 (SQLITE_DEBUG): the planner's view of every table and
        // index of the schema: `tbl idx wdth hght flgs`. One row per table (`idx` NULL; the
        // MultiLoad of "ssiii" ends with OP_ResultRow), then one per index with the table's name
        // still in register 1 ("siiiX" loads registers 2..5 and leaves the row to the caller).
        45 => {
            p.n_mem = 5;
            sqlite3_code_verify_schema(p, i_db);
            for tab in schema_tables(p, i_db as usize) {
                let table = p.tab(tab).clone();
                row(p, vec![
                    preferred_table_name(&table.z_name).into(),
                    PragmaCell::Null,
                    i32::from(table.sz_tab_row).into(),
                    i32::from(table.n_row_log_est).into(),
                    (table.tab_flags as i32).into(),
                ]);
                for &idx in &table.p_index {
                    let index = p.idx(idx).clone();
                    p.v.load_string(2, &index.z_name);
                    p.v.add_op2(OP_Integer, i32::from(index.sz_idx_row), 3);
                    p.v.add_op2(OP_Integer, i32::from(index.ai_row_log_est.first().copied().unwrap_or(0)), 4);
                    p.v.add_op2(OP_Integer, i32::from(index.has_stat1), 5);
                    p.v.add_op2(OP_ResultRow, 1, 5);
                }
            }
        }
        15 => foreign_key_check(p, i_db, right, z_db.as_deref()),
        16 => foreign_key_list(p, right, z_db.as_deref()),
        19 => {
            // incremental_vacuum, pragma.c:861
            let limit = right
                .and_then(sqlite3_get_int32)
                .filter(|n| *n > 0)
                .unwrap_or(i32::MAX);
            sqlite3_begin_write_operation(p, false, i_db);
            p.v.add_op2(OP_Integer, limit, 1);
            let addr = p.v.add_op1(OP_IncrVacuum, i_db);
            p.v.add_op1(OP_ResultRow, 1);
            p.v.add_op2(OP_AddImm, 1, -1);
            p.v.add_op2(OP_IfPos, 1, addr);
            p.v.jump_here(addr);
        }
        20 => index_info(p, pragma.arg != 0, right, z_db.as_deref()),
        21 => index_list(p, right, z_db.as_deref()),
        22 => integrity_check(p, &name, i_db, z_db.is_some(), right, value),
        26 => {
            // pragma.c:687–727: a bare query reads the connection default;
            // qualified queries and successful assignments read the pager mode.
            let mode = right.and_then(|z| if z.eq_ignore_ascii_case("exclusive") { Some(1u8) }
                else if z.eq_ignore_ascii_case("normal") { Some(0) } else { None });
            let result = if z_db.is_none() && mode.is_none() {
                host_int(p, i_db, "default_locking_mode")
            } else {
                let Some(current) = host_int(p, i_db, "locking_mode") else { return; };
                let result = if let Some(mode) = mode {
                    let Some(can_set) = host_int(p, i_db, "locking_mode_settable") else { return; };
                    p.db.host.note_pragma_effect(PrepareEffect::LockingMode {
                        i_db: z_db.as_ref().map(|_| i_db as usize), mode,
                    });
                    if can_set != 0 { i64::from(mode) } else { current }
                } else { current };
                Some(result)
            };
            if let Some(mode) = result {
                p.v.load_string(1, if mode != 0 { "exclusive" } else { "normal" });
                p.v.add_op2(OP_ResultRow, 1, 1);
            }
        }
        23 => {
            // journal_mode, pragma.c:733
            let mut mode = right.and_then(resolve_journal_mode).map_or(-1, |(mode, _)| mode);
            if mode == 2 && p.db.flags & SQLITE_Defensive != 0 {
                mode = -1;
            }
            for i in (0..p.db.a_db.len()).rev() {
                if p.db.a_db[i].has_bt && (i == i_db as usize || (z_db.is_none() && mode >= 0)) {
                    p.v.uses_btree(i as i32, p.db.a_db[i].sharable);
                    p.v.add_op3(OP_JournalMode, i as i32, 1, mode);
                }
            }
            p.v.add_op2(OP_ResultRow, 1, 1);
        }
        24 => {
            // pragma.c:780–788: the conversion's value is used even on error.
            let limit = if let Some(z) = right {
                let n = sqlite3_dec_or_hex_to_i64(z).0.max(-1);
                p.db.host
                    .note_pragma_effect(PrepareEffect::JournalSizeLimit {
                        i_db: i_db as usize,
                        limit: n,
                    });
                Some(n)
            } else {
                host_int(p, i_db, "journal_size_limit")
            };
            if let Some(n) = limit {
                return_int(p, n);
            }
        }
        27 => {
            // page_count / max_page_count, pragma.c:673
            sqlite3_code_verify_schema(p, i_db);
            p.n_mem += 1;
            if name.as_bytes()[0].eq_ignore_ascii_case(&b'p') {
                p.v.add_op2(OP_Pagecount, i_db, p.n_mem);
            } else {
                let n = right.map_or(0, max_page_count_request) as i32;
                p.v.add_op3(OP_MaxPgcnt, i_db, p.n_mem, n);
            }
            p.v.add_op2(OP_ResultRow, p.n_mem, 1);
        }
        30 => optimize(p, i_db, right, z_db.as_deref()),
        31 => {
            // page_size: a setter emits no program
            if right.is_none() {
                if let Some(n) = host_int(p, i_db, "page_size") {
                    return_int(p, n);
                }
            } else {
                p.db.host.note_pragma_effect(PrepareEffect::PageSize { i_db: i_db as usize, size: sqlite3_get_int32(right.unwrap()).unwrap_or(0) });
            }
        }
        32 => {
            for name in pragma_names() {
                row(p, vec![name.into()]);
            }
        }
        33 => {
            // pragma.c:624–640: an unqualified assignment applies to all Btrees.
            let mode = if let Some(z) = right {
                let mode = if z.eq_ignore_ascii_case("fast") {
                    2
                } else {
                    u8::from(get_boolean(z, false))
                };
                p.db.host.note_pragma_effect(PrepareEffect::SecureDelete {
                    i_db: z_db.as_ref().map(|_| i_db as usize),
                    mode,
                });
                Some(i64::from(mode))
            } else {
                host_int(p, i_db, "secure_delete")
            };
            if let Some(n) = mode {
                return_int(p, n);
            }
        }
        34 => {
            // pragma.c:2444–2446: sqlite3_db_release_memory runs while preparing.
            p.db.host.note_pragma_effect(PrepareEffect::ShrinkMemory);
        }
        18 => {
            // pragma.c PragTyp_HARD_HEAP_LIMIT: the limit can be activated or lowered, not
            // raised or deactivated.
            if let Some(n) = right.and_then(dec_or_hex) {
                let prior = hard_heap_limit64(-1);
                if n > 0 && (prior == 0 || prior > n) {
                    hard_heap_limit64(n);
                }
            }
            return_int(p, hard_heap_limit64(-1));
        }
        35 => {
            // pragma.c PragTyp_SOFT_HEAP_LIMIT
            if let Some(n) = right.and_then(dec_or_hex) {
                soft_heap_limit64(n);
            }
            return_int(p, soft_heap_limit64(-1));
        }
        36 => {
            // pragma.c:1132–1153: pDb->safety_level is one greater than the result.
            if let Some(z) = right {
                if !p.db.auto_commit {
                    p.error_msg("Safety level may not be changed inside a transaction");
                } else if i_db != 1 {
                    // pragma.c:1166 (trunk 9f59d9e): mask to 0x7 before adding 1
                    let level = if z.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                        sqlite3_get_int32(z).unwrap_or(0) & 0x7
                    } else {
                        i32::from(get_safety_level(z, false, 1))
                    };
                    let level = ((level.wrapping_add(1) & 7).max(1) - 1) as u8;
                    p.db.host.note_pragma_effect(PrepareEffect::Synchronous { i_db: i_db as usize, level });
                }
            } else if let Some(n) = host_int(p, i_db, "synchronous") { return_int(p, n); }
        }
        37 => table_info(p, pragma.arg != 0, right, z_db.as_deref()),
        38 => table_list(p, right, z_db.as_deref()),
        39 => {
            // pragma.c:159–192,992–997: changeTempStorage runs during prepare.
            let Some(current) = host_int(p, i_db, "temp_store") else { return; };
            if let Some(z) = right {
                let mode = get_temp_store(z);
                if i64::from(mode) != current {
                    let Some(temp_txn) = host_int(p, 1, "temp_transaction") else { return; };
                    if p.db.a_db[1].has_bt && (!p.db.auto_commit || temp_txn != 0) {
                        p.error_msg("temporary storage cannot be changed from within a transaction");
                        return;
                    }
                    p.db.host.note_pragma_effect(PrepareEffect::TempStore(mode));
                }
            } else { return_int(p, current); }
        }
        40 => {
            if let Some(directory) = right {
                p.db.host.note_pragma_effect(PrepareEffect::TempStoreDirectory(directory.to_owned()));
            } else if let Some(directory) = p.db.host.pragma_temp_directory() {
                p.v.load_string(1, &directory);
                p.v.add_op2(OP_ResultRow, 1, 1);
            }
        }
        41 => {
            if let Some(n) = right.and_then(worker_threads_setting) {
                p.db.a_limit[SQLITE_LIMIT_WORKER_THREADS as usize] = n;
                p.db.host.note_pragma_effect(PrepareEffect::WorkerThreads(n));
            }
            return_int(p, i64::from(p.db.a_limit[SQLITE_LIMIT_WORKER_THREADS as usize]));
        }
        42 => {
            // pragma.c:2428–2435: sqlite3Atoi failure disables the callback.
            let value = right.map(|z| sqlite3_get_int32(z).unwrap_or(0).max(0));
            if let Some(n) = value { p.db.host.note_pragma_effect(PrepareEffect::WalAutocheckpoint(n)); }
            if let Some(n) = value.map(i64::from).or_else(|| host_int(p, i_db, "wal_autocheckpoint")) { return_int(p, n); }
        }
        43 => {
            // wal_checkpoint, pragma.c:2407
            p.n_mem = 3;
            let mode = match right.unwrap_or("").to_ascii_lowercase().as_str() {
                "full" => 1,
                "restart" => 2,
                "truncate" => 3,
                "noop" => -1, // SQLITE_CHECKPOINT_NOOP, sqlite3.h
                _ => 0,
            };
            p.v.add_op3(
                OP_Checkpoint,
                if z_db.is_some() { i_db } else { 12 },
                mode,
                1,
            );
            p.v.add_op2(OP_ResultRow, 1, 3);
        }
        _ => p.not_supported("PRAGMA handler (V6b)"),
    }
}

/// `sqlite3PreferredTableName()` (build.c): the current names of the legacy schema tables.
fn preferred_table_name(name: &str) -> String {
    if name.len() > 7 && name[..7].eq_ignore_ascii_case("sqlite_") {
        if name[7..].eq_ignore_ascii_case("master") {
            return "sqlite_schema".to_owned();
        }
        if name[7..].eq_ignore_ascii_case("temp_master") {
            return "sqlite_temp_schema".to_owned();
        }
    }
    name.to_owned()
}

fn schema_tables(p: &Parse, i_db: usize) -> Vec<TableId> {
    p.a_schema[i_db].tbl_order.ids()
}

fn table_list(p: &mut Parse, right: Option<&str>, z_db: Option<&str>) {
    p.n_mem = 6;
    crate::ddl::sqlite3_code_verify_named_schema(p, z_db);
    for i in 0..p.db.a_db.len() {
        let db = p.db.a_db[i].z_db_s_name.clone();
        if z_db.is_some_and(|name| !name.eq_ignore_ascii_case(&db)) {
            continue;
        }
        // pragma.c:1292–1320: the dummy SELECT names the table WITHOUT a schema.
        // A name in main/temp can therefore hide a view of an attached database,
        // leaving that view's nCol at zero. Restart the hash scan as C does.
        for _ in 0..schema_tables(p, i).len() {
            let Some(tab) = schema_tables(p, i)
                .into_iter()
                .find(|&tab| p.tab(tab).a_col.is_empty())
            else {
                break;
            };
            let name = p.tab(tab).z_name.clone();
            let resolved = sqlite3_locate_table(p, 0, &name, None);
            // "(void)sqlite3_prepare_v3(db, zSql, -1, SQLITE_PREPARE_DONT_LOG, &pDummy, 0)": a
            // statement of its own, whose error is dropped; a view that cannot be resolved
            // keeps nCol at 0 (viewGetColumnNames: "if( pSelTab==0 ){ pTable->nCol = 0;")
            if resolved.nn() {
                let saved = (p.n_err, p.z_err_msg.take(), p.rc, p.err_byte_offset);
                let rc = crate::select::sqlite3_view_get_column_names(p, resolved);
                if p.unsupported.is_some() {
                    return;
                }
                if rc != 0 {
                    p.tabm(resolved).a_col.clear();
                }
                (p.n_err, p.z_err_msg, p.rc, p.err_byte_offset) = saved;
            }
        }
        for tab in schema_tables(p, i) {
            let table = p.tab(tab);
            if right.is_some_and(|name| !name.eq_ignore_ascii_case(&table.z_name)) {
                continue;
            }
            let name = match table.z_name.as_str() {
                "sqlite_master" => "sqlite_schema",
                "sqlite_temp_master" => "sqlite_temp_schema",
                name => name,
            };
            let typ = if table.is_view() {
                "view"
            } else if table.is_virtual() {
                "virtual"
            } else if table.tab_flags & TF_Shadow != 0 {
                "shadow"
            } else {
                "table"
            };
            let vals = vec![
                db.clone().into(),
                name.into(),
                typ.into(),
                i32::from(table.n_col()).into(),
                i32::from(!table.has_rowid()).into(),
                i32::from(table.tab_flags & TF_Strict != 0).into(),
            ];
            row(p, vals);
        }
    }
}

// pragma.c:389, integrityCheckResultRow(v, iCur, iCol). (trunk 13f31dd) If iCol is not
// negative, then after the result row has been output, also load column iCol of cursor iCur
// into register 3, to ensure the cursor's column cache is valid after it is invalidated by
// the OP_ResultRow.
fn integrity_check_result_row(v: &mut Vdbe, i_cur: i32, i_col: i32) -> i32 {
    v.add_op2(OP_ResultRow, 3, 1);
    let addr = v.add_op3(OP_IfPos, 1, v.current_addr() + 2, 1);
    v.add_op0(OP_Halt);
    if i_col >= 0 {
        v.add_op3(OP_Column, i_cur, i_col, 3);
        v.typeof_column(3, OPFLAG_TYPEOFARG as u16);
    }
    addr
}

/// `SQLITE_INTEGRITY_CHECK_ERROR_MAX` (pragma.c): the default maximum number of errors.
const SQLITE_INTEGRITY_CHECK_ERROR_MAX: i32 = 100;

/// pragma.c:402, tableSkipIntegrityCheck.
fn table_skip_integrity_check(p: &Parse, tab: TableId, obj_tab: TableId) -> bool {
    if obj_tab.nn() {
        tab != obj_tab
    } else {
        p.tab(tab).tab_flags & TF_Imposter != 0
    }
}

/// pragma.c:430 (trunk 36b10ec), `integrityCkHasRoot`: views and virtual tables have root
/// page 0; leave them out of a full check because a 0 in slot 0 means a partial check.
fn integrity_ck_has_root(p: &Parse, tab: TableId, obj_tab: TableId) -> bool {
    p.tab(tab).has_rowid() && (obj_tab.nn() || p.tab(tab).is_ordinary())
}

/// pragma.c:1701–2226, PragTyp_INTEGRITY_CHECK: `PRAGMA [schema.]integrity_check[(N|table)]`
/// and `PRAGMA [schema.]quick_check[(N|table)]`. `explicit_db`: the pragma named a schema
/// (`pId2->z`); `value`: the argument token (`pValue`).
#[cold]
fn integrity_check(p: &mut Parse, name: &str, i_db: i32, explicit_db: bool, right: Option<&str>, value: Option<&Token>) {
    integrity_check_impl(p, name, i_db, explicit_db, right, value, false);
}

#[cold]
fn integrity_check_impl(
    p: &mut Parse,
    name: &str,
    i_db: i32,
    explicit_db: bool,
    right: Option<&str>,
    value: Option<&Token>,
    #[allow(unused_variables)] include_fk: bool,
) {
    use crate::delete::{sqlite3_generate_index_key_full, sqlite3_open_table_and_indices, sqlite3_resolve_part_idx_label};
    use crate::expr::{sqlite3_clear_temp_reg_cache, sqlite3_get_temp_range, sqlite3_release_temp_range, sqlite3_touch_register};
    use crate::exprcode::{sqlite3_column_default, sqlite3_expr_code_get_column_of_table, sqlite3_expr_code_load_index_column, sqlite3_expr_if_false, sqlite3_expr_if_true};
    const A_STD_TYPE_MASK: [u16; 6] = [0x1f, 0x18, 0x11, 0x11, 0x13, 0x14];

    let is_quick = name.as_bytes().first().is_some_and(|c| c.eq_ignore_ascii_case(&b'q'));
    let i_db = if explicit_db { i_db } else { -1 };
    p.n_mem = 6;

    // Set the maximum error count
    let mut mx_err = SQLITE_INTEGRITY_CHECK_ERROR_MAX;
    let mut obj_tab = TableId::NULL;
    if let Some(z_right) = right {
        if let Some(n) = value.and_then(|t| sqlite3_get_int32(p.tok_str(t))) {
            mx_err = if n <= 0 { SQLITE_INTEGRITY_CHECK_ERROR_MAX } else { n };
        } else {
            let z_db = (i_db >= 0).then(|| p.db.a_db[i_db as usize].z_db_s_name.clone());
            obj_tab = sqlite3_locate_table(p, 0, z_right, z_db.as_deref());
        }
    }
    p.v.add_op2(OP_Integer, mx_err - 1, 1); // reg[1] holds errors left

    // Do an integrity check on each database file
    for i in 0..p.db.a_db.len() {
        if i_db >= 0 && i as i32 != i_db {
            continue;
        }
        sqlite3_code_verify_schema(p, i as i32);
        p.ok_const_factor = false; // tag-20230327-1

        // Begin by finding the root pages numbers for all tables and indices in the database.
        let tabs = if i < p.a_schema.len() { schema_tables(p, i) } else { Vec::new() };
        let mut a_root: Vec<u32> = Vec::new();
        if obj_tab.nn() {
            a_root.push(0);
        }
        for &tab in &tabs {
            if table_skip_integrity_check(p, tab, obj_tab) {
                continue;
            }
            if integrity_ck_has_root(p, tab, obj_tab) {
                a_root.push(p.tab(tab).tnum);
            }
            for &ix in &p.tab(tab).p_index {
                a_root.push(p.idx(ix).tnum);
            }
        }
        if a_root.len() == obj_tab.nn() as usize {
            continue;
        }
        let cnt = a_root.len() as i32;

        // Make sure sufficient number of registers have been allocated
        sqlite3_touch_register(p, 8 + cnt);
        p.v.add_op3(OP_Null, 0, 8, 8 + cnt);
        sqlite3_clear_temp_reg_cache(p);

        // Do the b-tree integrity checks
        p.v.add_op4(OP_IntegrityCk, 1, cnt, 8, P4::IntArray(a_root));
        p.v.change_p5(i as u16);
        let addr = p.v.add_op1(OP_IsNull, 2);
        let z_db_t = p.db.a_db[i].z_db_s_name.clone();
        let banner = p.mprintf_s("*** in database %s ***\n", &pf![z_db_t]);
        p.v.load_string(3, &banner);
        p.v.add_op3(OP_Concat, 2, 3, 3);
        integrity_check_result_row(&mut p.v, 0, -1);
        p.v.jump_here(addr);

        // Check that the indexes all have the right number of rows
        let mut cnt = obj_tab.nn() as i32;
        p.v.load_string(2, "wrong # of entries in index ");
        for &tab in &tabs {
            if table_skip_integrity_check(p, tab, obj_tab) {
                continue;
            }
            let idxs = p.tab(tab).p_index.clone();
            let i_tab = if integrity_ck_has_root(p, tab, obj_tab) {
                cnt += 1;
                cnt - 1
            } else if !p.tab(tab).has_rowid() {
                cnt + idxs.iter().take_while(|&&ix| !p.idx(ix).is_primary_key()).count() as i32
            } else {
                0
            };
            for ix in idxs {
                if p.idx(ix).p_part_idx_where.is_null() {
                    let addr = p.v.add_op3(OP_Eq, 8 + cnt, 0, 8 + i_tab);
                    let z_name = p.idx(ix).z_name.clone();
                    p.v.load_string(4, &z_name);
                    p.v.add_op3(OP_Concat, 4, 2, 3);
                    integrity_check_result_row(&mut p.v, 0, -1);
                    p.v.jump_here(addr);
                }
                cnt += 1;
            }
        }

        // Make sure all the indices are constructed correctly.
        let mut cnt = obj_tab.nn() as i32;
        for &tab in &tabs {
            if table_skip_integrity_check(p, tab, obj_tab) {
                continue;
            }
            // (trunk 97c66fe, 36b10ec) Count the indexes the same way as for aRoot[] above
            if integrity_ck_has_root(p, tab, obj_tab) {
                cnt += 1;
            }
            let reg_idx_cnt = 8 + cnt; // reg[regIdxCnt+j] is the size of index j
            let mut n_part_idx = 0; // Number of partial indexes
            for &ix in &p.tab(tab).p_index {
                cnt += 1;
                if p.idx(ix).p_part_idx_where.nn() {
                    n_part_idx += 1;
                }
            }
            if !p.tab(tab).is_ordinary() {
                continue;
            }
            let has_rowid = p.tab(tab).has_rowid();
            // (trunk 67a23f5) quick_check also verifies the PRIMARY KEY order
            let (pk, r2) = if has_rowid {
                (IndexId::NULL, 0)
            } else {
                let pk = sqlite3_primary_key_index(p, tab);
                let n_key_col = i32::from(p.idx(pk).n_key_col);
                let r2 = sqlite3_get_temp_range(p, n_key_col);
                p.v.add_op3(OP_Null, 1, r2, r2 + n_key_col - 1);
                (pk, r2)
            };
            let (mut i_data_cur, mut i_idx_cur) = (0, 0);
            sqlite3_open_table_and_indices(p, tab, OP_OpenRead, 0, 1, None, &mut i_data_cur, &mut i_idx_cur);
            // reg[7] counts the number of entries in the table.
            p.v.add_op2(OP_Integer, 0, 7);
            let idxs = p.tab(tab).p_index.clone();
            // (trunk 97c66fe, 138f51a) Count the rows that satisfy the WHERE clause of each
            // partial index. After the loop, compare each count with the number of entries in
            // that index.
            let mut reg_part_cnt = 0; // Row counts for the partial indexes
            if !is_quick && n_part_idx > 0 {
                reg_part_cnt = sqlite3_get_temp_range(p, n_part_idx);
                for i_part in 0..n_part_idx {
                    p.v.add_op2(OP_Integer, 0, reg_part_cnt + i_part);
                }
            }
            p.v.add_op2(OP_Rewind, i_data_cur, 0);
            let loop_top = p.v.add_op2(OP_AddImm, 7, 1);

            // Fetch the right-most column from the table. This will cause the entire record
            // header to be parsed and sanity checked.
            let mx_col = if has_rowid {
                // (trunk 13f31dd) "mxCol = pTab->nNVCol-1;"
                i32::from(p.tab(tab).n_nv_col) - 1
            } else {
                // COLFLAG_VIRTUAL columns are not included in the WITHOUT ROWID PK index
                // column-count, so there is no need to account for them in this case.
                let pk = sqlite3_primary_key_index(p, tab);
                i32::from(p.idx(pk).n_column) - 1
            };
            p.v.add_op3(OP_Column, i_data_cur, mx_col, 3);
            p.v.typeof_column(3, OPFLAG_TYPEOFARG as u16);

            if pk.nn() {
                // Verify WITHOUT ROWID keys are in ascending order
                let n_key_col = i32::from(p.idx(pk).n_key_col);
                let a1 = p.v.add_op4_int(OP_IdxGT, i_data_cur, 0, r2, n_key_col);
                p.v.add_op1(OP_IsNull, r2);
                let z_name_t = p.tab(tab).z_name.clone();
                let z_err = p.mprintf_s("row not in PRIMARY KEY order for %s", &pf![z_name_t]);
                p.v.load_string(3, &z_err);
                integrity_check_result_row(&mut p.v, i_data_cur, mx_col);
                p.v.jump_here(a1);
                p.v.jump_here(a1 + 1);
                for j in 0..n_key_col {
                    sqlite3_expr_code_load_index_column(p, pk, i_data_cur, j, r2 + j);
                }
            }

            // Verify datatypes for all columns
            let b_strict = p.tab(tab).tab_flags & TF_Strict != 0;
            for j in 0..p.tab(tab).a_col.len() {
                if j as i32 == i32::from(p.tab(tab).i_p_key) {
                    continue;
                }
                let (not_null, e_c_type, affinity, col_flags, has_dflt) = {
                    let col = &p.tab(tab).a_col[j];
                    (col.not_null != 0, col.e_c_type, col.affinity, col.col_flags, col.i_dflt != 0)
                };
                let do_type_check = if b_strict {
                    i32::from(e_c_type) > COLTYPE_ANY
                } else {
                    affinity > SQLITE_AFF_BLOB
                };
                if !not_null && !do_type_check {
                    continue;
                }

                // Compute the operands that will be needed for OP_IsType
                let mut p4 = StorageClass::Null as i32;
                let (p1, p3);
                if col_flags & COLFLAG_VIRTUAL as u16 != 0 {
                    sqlite3_expr_code_get_column_of_table(p, tab, i_data_cur, j as i32, 3);
                    p1 = -1;
                    p3 = 3;
                } else {
                    if has_dflt {
                        let x = crate::auth::sqlite3_column_expr_auth(p, tab, j);
                        if let Some(dflt) = crate::build_tab::sqlite3_value_from_expr(p, x, affinity) {
                            p4 = match dflt {
                                sqliters_types::Value::Integer(_) => StorageClass::Integer,
                                sqliters_types::Value::Real(_) => StorageClass::Float,
                                sqliters_types::Value::Text(_) | sqliters_types::Value::RawText(_) => StorageClass::Text,
                                sqliters_types::Value::Blob(_) => StorageClass::Blob,
                                sqliters_types::Value::Null => StorageClass::Null,
                            } as i32;
                        }
                    }
                    p1 = i_data_cur;
                    p3 = if has_rowid {
                        sqlite3_table_column_to_storage(p.tab(tab), j as i32)
                    } else {
                        let pk = sqlite3_primary_key_index(p, tab);
                        sqlite3_table_column_to_index(p.idx(pk), j as i32)
                    };
                }

                let label_error = p.v.make_label();
                let label_ok = p.v.make_label();
                let (z_tab, z_col) = (p.tab(tab).z_name.clone(), p.tab(tab).a_col[j].z_cn_name.clone());
                if not_null {
                    // (1) NOT NULL columns may not contain a NULL
                    let jmp2 = p.v.add_op4_int(OP_IsType, p1, label_ok, p3, p4);
                    let jmp3 = if p1 < 0 {
                        p.v.change_p5(0x0f); // INT, REAL, TEXT, or BLOB
                        jmp2
                    } else {
                        p.v.change_p5(0x0d); // INT, TEXT, or BLOB
                        // OP_IsType does not detect NaN values in the database file which
                        // should be treated as a NULL: load the actual data using OP_Column.
                        p.v.add_op3(OP_Column, p1, p3, 3);
                        sqlite3_column_default(p, tab, j as i32, 3);
                        p.v.add_op2(OP_NotNull, 3, label_ok)
                    };
                    let z = p.mprintf_s("NULL value in %s.%s", &pf![z_tab, z_col]);
                    p.v.load_string(3, &z);
                    if do_type_check {
                        p.v.goto(label_error);
                        p.v.jump_here(jmp2);
                        p.v.jump_here(jmp3);
                    }
                }
                if b_strict && do_type_check {
                    // (2) Datatype must be exact for non-ANY columns in STRICT tables
                    p.v.add_op4_int(OP_IsType, p1, label_ok, p3, p4);
                    p.v.change_p5(A_STD_TYPE_MASK[e_c_type as usize - 1]);
                    let z_err = p.mprintf_s("non-%s value in %s.%s", &pf![STD_TYPE[e_c_type as usize - 1].0, z_tab, z_col]);
                    p.v.load_string(3, &z_err);
                } else if !b_strict && affinity == SQLITE_AFF_TEXT {
                    // (3) Datatype for TEXT columns in non-STRICT tables must be NULL, TEXT,
                    // or BLOB.
                    p.v.add_op4_int(OP_IsType, p1, label_ok, p3, p4);
                    p.v.change_p5(0x1c); // NULL, TEXT, or BLOB
                    let z = p.mprintf_s("NUMERIC value in %s.%s", &pf![z_tab, z_col]);
                    p.v.load_string(3, &z);
                } else if !b_strict && affinity >= SQLITE_AFF_NUMERIC {
                    // (4) Datatype for numeric columns in non-STRICT tables must not be a TEXT
                    // value that can be converted to numeric.
                    p.v.add_op4_int(OP_IsType, p1, label_ok, p3, p4);
                    p.v.change_p5(0x1b); // NULL, INT, FLOAT, or BLOB
                    if p1 >= 0 {
                        sqlite3_expr_code_get_column_of_table(p, tab, i_data_cur, j as i32, 3);
                    }
                    p.v.add_op4(OP_Affinity, 3, 1, 0, P4::Static("C"));
                    p.v.add_op4_int(OP_IsType, -1, label_ok, 3, p4);
                    p.v.change_p5(0x1c); // NULL, TEXT, or BLOB
                    let z = p.mprintf_s("TEXT value in %s.%s", &pf![z_tab, z_col]);
                    p.v.load_string(3, &z);
                }
                p.v.resolve_label(label_error);
                integrity_check_result_row(&mut p.v, i_data_cur, mx_col);
                p.v.resolve_label(label_ok);
            }

            // Verify CHECK constraints
            if p.tab(tab).p_check.nn() && p.db.flags & SQLITE_IgnoreChecks == 0 {
                let check = crate::expr::sqlite3_expr_list_dup(p, p.tab(tab).p_check, 0);
                let addr_ck_fault = p.v.make_label();
                let addr_ck_ok = p.v.make_label();
                p.i_self_tab = i_data_cur + 1;
                let exprs: Vec<ExprId> = p.l(check).a.iter().map(|item| item.p_expr).collect();
                for &e in exprs.iter().skip(1).rev() {
                    sqlite3_expr_if_false(p, e, addr_ck_fault, 0);
                }
                sqlite3_expr_if_true(p, exprs[0], addr_ck_ok, SQLITE_JUMPIFNULL);
                p.v.resolve_label(addr_ck_fault);
                p.i_self_tab = 0;
                let z_name_t = p.tab(tab).z_name.clone();
                let z_err = p.mprintf_s("CHECK constraint failed in %s", &pf![z_name_t]);
                p.v.load_string(3, &z_err);
                integrity_check_result_row(&mut p.v, 0, -1);
                p.v.resolve_label(addr_ck_ok);
            }

            if !is_quick {
                // Validate index entries for the current row
                let mut prior = IndexId::NULL;
                let mut r1 = -1;
                let mut i_part = 0;
                for (j, &ix) in idxs.iter().enumerate() {
                    let j = j as i32;
                    let ck_uniq = p.v.make_label();
                    if pk == ix {
                        continue;
                    }
                    let mut jmp3 = 0;
                    r1 = sqlite3_generate_index_key_full(p, ix, i_data_cur, 0, false, Some(&mut jmp3), prior, r1);
                    prior = ix;
                    let (n_column, n_key_col) = (i32::from(p.idx(ix).n_column), i32::from(p.idx(ix).n_key_col));
                    let z_idx = p.idx(ix).z_name.clone();
                    if p.idx(ix).p_part_idx_where.nn() {
                        // Count this row for the partial index (trunk 97c66fe)
                        p.v.add_op2(OP_AddImm, reg_part_cnt + i_part, 1);
                        i_part += 1;
                    }
                    // Verify that an index entry exists for the current table row
                    p.v.add_op4_int(OP_Found, i_idx_cur + j, ck_uniq, r1, n_column);
                    let jmp2 = p.v.add_op3(OP_IFindKey, i_idx_cur + j, ck_uniq, r1);
                    p.v.change_p4(-1, p4_index_of(p, ix));
                    let z_err = p.mprintf_s("index %s stores an imprecise floating-point value for row ", &pf![z_idx]);
                    p.v.load_string(3, &z_err);
                    p.v.add_op3(OP_Concat, 7, 3, 3);
                    integrity_check_result_row(&mut p.v, 0, -1);
                    p.v.add_op2(OP_Goto, 0, ck_uniq);

                    p.v.jump_here(jmp2);
                    p.v.load_string(3, "row ");
                    p.v.add_op3(OP_Concat, 7, 3, 3);
                    p.v.load_string(4, " missing from index ");
                    p.v.add_op3(OP_Concat, 4, 3, 3);
                    let jmp5 = p.v.load_string(4, &z_idx);
                    p.v.add_op3(OP_Concat, 4, 3, 3);
                    let jmp4 = integrity_check_result_row(&mut p.v, 0, -1);
                    p.v.resolve_label(ck_uniq);

                    // The OP_IdxRowid opcode only works correctly if the index record does
                    // not have any extra bytes at the end. Verify that this is the case.
                    if has_rowid {
                        p.v.add_op2(OP_IdxRowid, i_idx_cur + j, 3);
                        let jmp7 = p.v.add_op3(OP_Eq, 3, 0, r1 + n_column - 1);
                        p.v.load_string(3, "rowid not at end-of-record for row ");
                        p.v.add_op3(OP_Concat, 7, 3, 3);
                        p.v.load_string(4, " of index ");
                        p.v.goto(jmp5 - 1);
                        p.v.jump_here(jmp7);
                    }

                    // Any indexed columns with non-BINARY collations must still hold the
                    // exact same text value as the table.
                    let mut label6 = 0;
                    for kk in 0..n_key_col {
                        if p.idx(ix).a_coll_static.get(kk as usize).copied().unwrap_or(false) {
                            continue;
                        }
                        if label6 == 0 {
                            label6 = p.v.make_label();
                        }
                        p.v.add_op3(OP_Column, i_idx_cur + j, kk, 3);
                        p.v.add_op3(OP_Ne, 3, label6, r1 + kk);
                    }
                    if label6 != 0 {
                        let jmp6 = p.v.add_op0(OP_Goto);
                        p.v.resolve_label(label6);
                        p.v.load_string(3, "row ");
                        p.v.add_op3(OP_Concat, 7, 3, 3);
                        p.v.load_string(4, " values differ from index ");
                        p.v.goto(jmp5 - 1);
                        p.v.jump_here(jmp6);
                    }

                    // For UNIQUE indexes, verify that only one entry exists with the current
                    // key. The entry is unique if (1) any column is NULL or (2) the next
                    // entry has a different key
                    if p.idx(ix).is_unique() {
                        let uniq_ok = p.v.make_label();
                        for kk in 0..n_key_col {
                            let i_col = i32::from(p.idx(ix).ai_column[kk as usize]);
                            if i_col >= 0 && p.tab(tab).a_col[i_col as usize].not_null != 0 {
                                continue;
                            }
                            p.v.add_op2(OP_IsNull, r1 + kk, uniq_ok);
                        }
                        let jmp6 = p.v.add_op1(OP_Next, i_idx_cur + j);
                        p.v.goto(uniq_ok);
                        p.v.jump_here(jmp6);
                        p.v.add_op4_int(OP_IdxGT, i_idx_cur + j, uniq_ok, r1, n_key_col);
                        p.v.load_string(3, "non-unique entry in index ");
                        p.v.goto(jmp5);
                        p.v.resolve_label(uniq_ok);
                    }
                    p.v.jump_here(jmp4);
                    sqlite3_resolve_part_idx_label(p, jmp3);
                }
            }
            p.v.add_op2(OP_Next, i_data_cur, loop_top);
            p.v.jump_here(loop_top - 1);
            if reg_part_cnt != 0 {
                // Report any partial index whose size differs from its row count. The per-row
                // checks above find missing entries, so this finds the surplus ones.
                p.v.load_string(2, "wrong # of entries in index ");
                let mut i_part = 0;
                for (j, &ix) in idxs.iter().enumerate() {
                    if p.idx(ix).p_part_idx_where.is_null() {
                        continue;
                    }
                    let addr = p.v.add_op3(OP_Eq, reg_part_cnt + i_part, 0, reg_idx_cnt + j as i32);
                    let z_name = p.idx(ix).z_name.clone();
                    p.v.load_string(4, &z_name);
                    p.v.add_op3(OP_Concat, 4, 2, 3);
                    integrity_check_result_row(&mut p.v, 0, -1);
                    p.v.jump_here(addr);
                    i_part += 1;
                }
                sqlite3_release_temp_range(p, reg_part_cnt, n_part_idx);
            }
            if pk.nn() {
                let n_key_col = i32::from(p.idx(pk).n_key_col);
                sqlite3_release_temp_range(p, r2, n_key_col);
            }
        }

        // Second pass to invoke the xIntegrity method on all virtual tables.
        for &tab in &tabs {
            if table_skip_integrity_check(p, tab, obj_tab) || p.tab(tab).is_ordinary() || !p.tab(tab).is_virtual() {
                continue;
            }
            let module = p.tab(tab).vtab_args.first().cloned().flatten().unwrap_or_default();
            if p.tab(tab).a_col.is_empty() && p.db.host.vtab_module(&module, false).is_none() {
                continue;
            }
            crate::select::sqlite3_view_get_column_names(p, tab);
            let Some(vtab) = p.tab(tab).vtab.as_ref() else {
                continue;
            };
            let connected = vtab.module_name.clone();
            if !p.db.host.vtab_module(&connected, false).is_some_and(|m| m.has_integrity) {
                continue;
            }
            p.v.add_op3(OP_VCheck, i as i32, 3, i32::from(is_quick));
            p.v.append_p4(p4_table_of(p, tab));
            let a1 = p.v.add_op1(OP_IsNull, 3);
            integrity_check_result_row(&mut p.v, 0, -1);
            p.v.jump_here(a1);
        }

        #[cfg(feature = "x-integrity-check-fk")]
        if include_fk {
            foreign_key_check_into_integrity(p, i as i32, obj_tab);
        }
    }
    let end = p.v.add_op2(OP_AddImm, 1, 1 - mx_err);
    p.v.add_op2(OP_IfNotZero, 1, end + 4);
    p.v.load_string(3, "ok");
    p.v.add_op2(OP_ResultRow, 3, 1);
    p.v.add_op0(OP_Halt);
    p.v.load_string(3, "database disk image is malformed");
    p.v.add_op2(OP_Goto, 0, end + 3);
    let malformed = p.v.current_addr() - 2;
    p.v.change_p3(0, malformed);
}

fn foreign_key_check(p: &mut Parse, i_db: i32, right: Option<&str>, z_db: Option<&str>) {
    use crate::expr::sqlite3_touch_register;
    use crate::exprcode::sqlite3_expr_code_get_column_of_table;
    use crate::fkey::sqlite3_fk_locate_index;
    let result = p.n_mem + 1;
    p.n_mem += 5;
    let reg_row = p.n_mem;
    let tables = if let Some(name) = right {
        // C only calls LocateTable if the original database hash is nonempty.
        if schema_tables(p, i_db as usize).is_empty() {
            Vec::new()
        } else {
            vec![sqlite3_locate_table(p, 0, name, z_db)]
        }
    } else {
        schema_tables(p, i_db as usize)
    };
    for tab in tables {
        if tab.is_null() || !p.tab(tab).is_ordinary() || p.tab(tab).p_fkey.is_empty() {
            continue;
        }
        let table = p.tab(tab).clone();
        let db = p.db.a_db[table.i_db as usize].z_db_s_name.clone();
        sqlite3_code_verify_schema(p, table.i_db);
        crate::schema::sqlite3_table_lock(p, table.i_db, table.tnum, 0, &table.z_name); // pragma.c:1592
        sqlite3_touch_register(p, table.n_col() as i32 + reg_row);
        sqlite3_open_table(p, 0, table.i_db, tab, OP_OpenRead);
        p.v.load_string(result, &table.z_name);
        let count = table.p_fkey.len();
        for (k, fk) in table.p_fkey.iter().enumerate() {
            let parent = sqlite3_find_table(p, &fk.z_to, Some(&db));
            if parent.is_null() {
                continue;
            }
            let (pt, pn) = (p.tab(parent).tnum, p.tab(parent).z_name.clone());
            crate::schema::sqlite3_table_lock(p, table.i_db, pt, 0, &pn); // pragma.c:1601
            let Ok((idx, _)) = sqlite3_fk_locate_index(p, parent, (tab, k), false) else {
                return;
            };
            if idx.is_null() {
                sqlite3_open_table(p, k as i32 + 1, table.i_db, parent, OP_OpenRead);
            } else {
                p.v.add_op3(
                    OP_OpenRead,
                    k as i32 + 1,
                    p.idx(idx).tnum as i32,
                    table.i_db,
                );
                sqlite3_vdbe_set_p4_key_info(p, idx);
            }
        }
        p.n_tab = p.n_tab.max(count as i32 + 1);
        let top = p.v.add_op1(OP_Rewind, 0);
        for (k, fk) in table.p_fkey.iter().enumerate() {
            let parent = sqlite3_find_table(p, &fk.z_to, Some(&db));
            let (idx, cols) = if parent.nn() {
                let Ok(pair) = sqlite3_fk_locate_index(p, parent, (tab, k), true) else {
                    return;
                };
                pair
            } else {
                (IndexId::NULL, None)
            };
            let ok = p.v.make_label();
            sqlite3_touch_register(p, reg_row + fk.a_col.len() as i32);
            for j in 0..fk.a_col.len() {
                let col = cols.as_ref().map_or(fk.a_col[j].0, |a| a[j]);
                sqlite3_expr_code_get_column_of_table(p, tab, 0, col, reg_row + j as i32);
                p.v.add_op2(OP_IsNull, reg_row + j as i32, ok);
            }
            if idx.nn() {
                let mut affinity = sqlite3_index_affinity_str(p, idx);
                affinity.truncate(fk.a_col.len());
                p.v.add_op4(
                    OP_Affinity,
                    reg_row,
                    fk.a_col.len() as i32,
                    0,
                    P4::Dynamic(affinity),
                );
                p.v.add_op4_int(OP_Found, k as i32 + 1, ok, reg_row, fk.a_col.len() as i32);
            } else if parent.nn() {
                p.v.add_op3(OP_SeekRowid, k as i32 + 1, p.v.current_addr() + 2, reg_row);
                p.v.goto(ok);
            }
            if table.has_rowid() {
                p.v.add_op2(OP_Rowid, 0, result + 1);
            } else {
                p.v.add_op2(OP_Null, 0, result + 1);
            }
            p.v.load_string(result + 2, &fk.z_to);
            p.v.add_op2(OP_Integer, k as i32, result + 3);
            p.v.add_op2(OP_ResultRow, result, 4);
            p.v.resolve_label(ok);
        }
        p.v.add_op2(OP_Next, 0, top + 1);
        p.v.jump_here(top);
    }
}

/// Emits foreign-key violation rows into `PRAGMA x_full_integrity_check` using the same
/// error budget register (`reg[1]`) and single-column output register (`reg[3]`) as
/// `integrity_check_impl` (`x-integrity-check-fk`, `U-C09`).
#[cfg(feature = "x-integrity-check-fk")]
fn foreign_key_check_into_integrity(p: &mut Parse, i_db: i32, obj_tab: TableId) {
    use crate::expr::sqlite3_touch_register;
    use crate::exprcode::sqlite3_expr_code_get_column_of_table;
    use crate::fkey::sqlite3_fk_locate_index;
    let tables = if obj_tab.nn() {
        vec![obj_tab]
    } else if (i_db as usize) < p.a_schema.len() {
        schema_tables(p, i_db as usize)
    } else {
        Vec::new()
    };
    let reg_tmp_id = p.n_mem + 1;
    let reg_tmp_msg = p.n_mem + 2;
    let reg_tmp_tail = p.n_mem + 3;
    let reg_row = p.n_mem + 4;
    p.n_mem += 5;
    for tab in tables {
        if tab.is_null() || !p.tab(tab).is_ordinary() || p.tab(tab).p_fkey.is_empty() {
            continue;
        }
        let table = p.tab(tab).clone();
        let db = p.db.a_db[table.i_db as usize].z_db_s_name.clone();
        sqlite3_touch_register(p, table.n_col() as i32 + reg_row);
        let base_cur = p.n_tab;
        sqlite3_open_table(p, base_cur, table.i_db, tab, OP_OpenRead);
        let count = table.p_fkey.len();
        for (k, fk) in table.p_fkey.iter().enumerate() {
            let parent = sqlite3_find_table(p, &fk.z_to, Some(&db));
            if parent.is_null() {
                continue;
            }
            let (pt, pn) = (p.tab(parent).tnum, p.tab(parent).z_name.clone());
            crate::schema::sqlite3_table_lock(p, table.i_db, pt, 0, &pn);
            let Ok((idx, _)) = sqlite3_fk_locate_index(p, parent, (tab, k), false) else {
                return;
            };
            if idx.is_null() {
                sqlite3_open_table(p, base_cur + k as i32 + 1, table.i_db, parent, OP_OpenRead);
            } else {
                p.v.add_op3(
                    OP_OpenRead,
                    base_cur + k as i32 + 1,
                    p.idx(idx).tnum as i32,
                    table.i_db,
                );
                sqlite3_vdbe_set_p4_key_info(p, idx);
            }
        }
        p.n_tab = p.n_tab.max(base_cur + count as i32 + 1);
        let top = p.v.add_op1(OP_Rewind, base_cur);
        for (k, fk) in table.p_fkey.iter().enumerate() {
            let parent = sqlite3_find_table(p, &fk.z_to, Some(&db));
            let (idx, cols) = if parent.nn() {
                let Ok(pair) = sqlite3_fk_locate_index(p, parent, (tab, k), true) else {
                    return;
                };
                pair
            } else {
                (IndexId::NULL, None)
            };
            let ok = p.v.make_label();
            sqlite3_touch_register(p, reg_row + fk.a_col.len() as i32);
            for j in 0..fk.a_col.len() {
                let col = cols.as_ref().map_or(fk.a_col[j].0, |a| a[j]);
                sqlite3_expr_code_get_column_of_table(p, tab, base_cur, col, reg_row + j as i32);
                p.v.add_op2(OP_IsNull, reg_row + j as i32, ok);
            }
            if idx.nn() {
                let mut affinity = sqlite3_index_affinity_str(p, idx);
                affinity.truncate(fk.a_col.len());
                p.v.add_op4(
                    OP_Affinity,
                    reg_row,
                    fk.a_col.len() as i32,
                    0,
                    P4::Dynamic(affinity),
                );
                p.v.add_op4_int(
                    OP_Found,
                    base_cur + k as i32 + 1,
                    ok,
                    reg_row,
                    fk.a_col.len() as i32,
                );
            } else if parent.nn() {
                p.v.add_op3(
                    OP_SeekRowid,
                    base_cur + k as i32 + 1,
                    p.v.current_addr() + 2,
                    reg_row,
                );
                p.v.goto(ok);
            }
            if table.has_rowid() {
                p.v.load_string(reg_tmp_msg, &format!("foreign key violation in table {} rowid ", table.z_name));
                p.v.add_op2(OP_Rowid, base_cur, reg_tmp_id);
                p.v.add_op3(OP_Concat, reg_tmp_id, reg_tmp_msg, 3);
                p.v.load_string(reg_tmp_tail, &format!(" referencing {} (fk {k})", fk.z_to));
                p.v.add_op3(OP_Concat, reg_tmp_tail, 3, 3);
            } else {
                p.v.load_string(
                    3,
                    &format!("foreign key violation in table {} referencing {} (fk {k})", table.z_name, fk.z_to),
                );
            }
            integrity_check_result_row(&mut p.v, 0, -1);
            p.v.resolve_label(ok);
        }
        p.v.add_op2(OP_Next, base_cur, top + 1);
        p.v.jump_here(top);
    }
}

fn optimize(p: &mut Parse, first_db: i32, right: Option<&str>, z_db: Option<&str>) {
    let mask = right.map_or(0xfffe, |z| sqlite3_get_int32(z).unwrap_or(0)) as u32;
    if mask & 2 == 0 {
        return;
    }
    let mut limit =
        if mask & 0x10 == 0 || (p.db.n_analysis_limit > 0 && p.db.n_analysis_limit < 2000) {
            0
        } else {
            2000
        };
    let cursor = p.n_tab;
    p.n_tab += 1;
    let last_db = if z_db.is_some() {
        first_db as usize
    } else {
        p.db.a_db.len() - 1
    };
    let mut checks = 0;
    let mut btrees = 0;
    for i_db in first_db as usize..=last_db {
        if i_db == 1 {
            continue;
        }
        sqlite3_code_verify_schema(p, i_db as i32);
        for tab in schema_tables(p, i_db) {
            let table = p.tab(tab).clone();
            if let Some(reason) = p.db.host.table_unsupported(i_db, &table.z_name) {
                p.not_supported(reason);
                return;
            }
            if !table.is_ordinary()
                || table
                    .z_name
                    .as_bytes()
                    .get(..7)
                    .is_some_and(|s| s.eq_ignore_ascii_case(b"sqlite_"))
            {
                continue;
            }
            let mut threshold = table.n_row_log_est;
            for &idx in &table.p_index {
                if !p.idx(idx).has_stat1 {
                    threshold = -1;
                }
            }
            if table.tab_flags & TF_MaybeReanalyze == 0
                && mask & 0x10000 == 0
                && (table.p_index.is_empty() || threshold >= 0)
            {
                continue;
            }
            checks += 1;
            if checks == 2 {
                sqlite3_begin_write_operation(p, false, i_db as i32);
            }
            btrees += table.p_index.len() + 1;
            sqlite3_open_table(p, cursor, i_db as i32, tab, OP_OpenRead);
            let dest = p.v.current_addr() + 2 + (mask & 1) as i32;
            if threshold >= 0 {
                p.v.add_op4_int(
                    OP_IfSizeBetween,
                    cursor,
                    dest,
                    if threshold >= 33 {
                        threshold as i32 - 33
                    } else {
                        -1
                    },
                    threshold as i32 + 33,
                );
            } else {
                p.v.add_op2(OP_Rewind, cursor, dest);
            }
            // pragma.c:2663 zSubSql = sqlite3MPrintf(db, "ANALYZE \"%w\".\"%w\"", zDbSName, zName); NULL (TOOBIG) is
            // coded as P4_DYNAMIC NULL, which OP_SqlExec runs as sqlite3_exec(db, NULL) = no statement
            let z_db_name = p.db.a_db[i_db].z_db_s_name.clone();
            let z_tab_name = table.z_name.clone();
            let sql = p
                .vmprintf("ANALYZE \"%w\".\"%w\"", &pf![z_db_name, z_tab_name])
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default();
            if mask & 1 != 0 {
                let reg = crate::expr::sqlite3_get_temp_reg(p);
                p.v.load_string(reg, &sql);
                p.v.add_op2(OP_ResultRow, reg, 1);
            } else {
                p.v.add_op4(
                    OP_SqlExec,
                    if limit != 0 { 2 } else { 0 },
                    limit,
                    0,
                    P4::dynamic(&sql),
                );
            }
        }
    }
    p.v.add_op0(OP_Expire);
    if limit > 0 && btrees > 100 {
        limit = (100 * limit / btrees as i32).max(100);
        for op in &mut p.v.a_op {
            if op.opcode == OP_SqlExec {
                op.p2 = limit;
            }
        }
    }
}

fn table_info(p: &mut Parse, extended: bool, right: Option<&str>, z_db: Option<&str>) {
    let Some(name) = right else {
        return;
    };
    crate::ddl::sqlite3_code_verify_named_schema(p, z_db);
    let tab = sqlite3_locate_table(p, LOCATE_NOERR as u32, name, z_db);
    if tab.is_null() {
        return;
    }
    p.n_mem = 7;
    crate::select::sqlite3_view_get_column_names(p, tab);
    let pk = sqlite3_primary_key_index(p, tab);
    let table = p.tab(tab).clone();
    let mut hidden = 0;
    for (i, col) in table.a_col.iter().enumerate() {
        let mut kind = 0;
        if col.col_flags & (COLFLAG_NOINSERT as u16) != 0 {
            if !extended {
                hidden += 1;
                continue;
            }
            kind = if col.col_flags & (COLFLAG_VIRTUAL as u16) != 0 {
                2
            } else if col.col_flags & (COLFLAG_STORED as u16) != 0 {
                3
            } else {
                1
            };
        }
        let key = if col.col_flags & (COLFLAG_PRIMKEY as u16) == 0 {
            0
        } else if pk.is_null() {
            1
        } else {
            p.idx(pk)
                .ai_column
                .iter()
                .position(|&n| n == i as i16)
                .map_or(table.a_col.len() + 1, |n| n + 1) as i32
        };
        let expr = sqlite3_column_expr(p, tab, i);
        let default = if kind >= 2 || expr.is_null() {
            None
        } else {
            Some(p.e(expr).z_token.clone().unwrap_or_default())
        };
        let mut vals = vec![
            (i as i32 - hidden).into(),
            col.z_cn_name.clone().into(),
            sqlite3_column_type(col, Some("")).unwrap_or("").into(),
            i32::from(col.not_null != 0).into(),
            default.into(),
            key.into(),
        ];
        if extended {
            vals.push(kind.into());
        }
        row(p, vals);
    }
}

fn index_info(p: &mut Parse, extended: bool, right: Option<&str>, z_db: Option<&str>) {
    let Some(name) = right else {
        return;
    };
    let mut idx = sqlite3_find_index(p, name, z_db);
    if idx.is_null() {
        let tab = sqlite3_locate_table(p, LOCATE_NOERR as u32, name, z_db);
        if tab.nn() && !p.tab(tab).has_rowid() {
            idx = sqlite3_primary_key_index(p, tab);
        }
    }
    if idx.is_null() {
        return;
    }
    let index = p.idx(idx).clone();
    p.n_mem = if extended { 6 } else { 3 };
    sqlite3_code_verify_schema(p, index.i_db);
    let n = if extended {
        index.n_column as usize
    } else {
        index.n_key_col as usize
    };
    for i in 0..n {
        let col = index.ai_column[i];
        let name = if col < 0 {
            None
        } else {
            Some(p.tab(index.p_table).a_col[col as usize].z_cn_name.clone())
        };
        let mut vals = vec![(i as i32).into(), (col as i32).into(), name.into()];
        if extended {
            vals.extend([
                i32::from(index.a_sort_order[i]).into(),
                index.az_coll[i].clone().into(),
                i32::from(i < index.n_key_col as usize).into(),
            ]);
        }
        row(p, vals);
    }
}

fn index_list(p: &mut Parse, right: Option<&str>, z_db: Option<&str>) {
    let Some(name) = right else {
        return;
    };
    let tab = sqlite3_find_table(p, name, z_db);
    if tab.is_null() {
        return;
    }
    p.n_mem = 5;
    sqlite3_code_verify_schema(p, p.tab(tab).i_db);
    for (i, id) in p.tab(tab).p_index.clone().iter().enumerate() {
        let idx = p.idx(*id);
        let vals = vec![
            (i as i32).into(),
            idx.z_name.clone().into(),
            i32::from(idx.is_unique()).into(),
            ["c", "u", "pk"][idx.idx_type as usize].into(),
            i32::from(idx.p_part_idx_where.nn()).into(),
        ];
        row(p, vals);
    }
}

fn foreign_key_list(p: &mut Parse, right: Option<&str>, z_db: Option<&str>) {
    let Some(name) = right else {
        return;
    };
    let tab = sqlite3_find_table(p, name, z_db);
    if tab.is_null() || !p.tab(tab).is_ordinary() || p.tab(tab).p_fkey.is_empty() {
        return;
    }
    p.n_mem = 8;
    sqlite3_code_verify_schema(p, p.tab(tab).i_db);
    let table = p.tab(tab).clone();
    let action = |n| match n {
        OE_SetNull => "SET NULL",
        OE_SetDflt => "SET DEFAULT",
        OE_Cascade => "CASCADE",
        OE_Restrict => "RESTRICT",
        _ => "NO ACTION",
    };
    for (i, fk) in table.p_fkey.iter().enumerate() {
        for (j, (from, to)) in fk.a_col.iter().enumerate() {
            row(
                p,
                vec![
                    (i as i32).into(),
                    (j as i32).into(),
                    fk.z_to.clone().into(),
                    table.a_col[*from as usize].z_cn_name.clone().into(),
                    to.clone().into(),
                    action(i32::from(fk.a_action[1])).into(),
                    action(i32::from(fk.a_action[0])).into(),
                    "NONE".into(),
                ],
            );
        }
    }
}
