//! The SQL functions of alter.c (`sqlite3AlterFunctions()`: `sqlite_rename_column`,
//! `sqlite_rename_table`, `sqlite_rename_test`, `sqlite_rename_quotefix`, `sqlite_drop_column`,
//! the constraint functions, `sqlite_fail` and `sqlite_check_type`). Several parse schema SQL
//! against the connection's schema (`sqlite3_context_db_handle()`), so the machine hands them
//! to its host ([`crate::vdbe::VdbeHost::alter_function`]).

use crate::vdbeaux::FuncDef;

/// `SQLITE_FUNC_INTERNAL`: a function that only SQL created by `sqlite3NestedParse()` may call
/// (or any SQL after `SQLITE_TESTCTRL_INTERNAL_FUNCTIONS`). Applications cannot set this flag.
pub const SQLITE_FUNC_INTERNAL: u32 = 0x0004_0000;

/// The names of alter.c's internal FuncDefs (`sqlite3AlterFunctions()`) whose port is the
/// host's.
const ALTER_FUNCS: [&str; 10] = [
    "sqlite_check_type",
    "sqlite_rename_column",
    "sqlite_rename_table",
    "sqlite_rename_test",
    "sqlite_drop_column",
    "sqlite_rename_quotefix",
    "sqlite_drop_constraint",
    "sqlite_fail",
    "sqlite_add_constraint",
    "sqlite_find_constraint",
];

/// True if `func` is one of alter.c's FuncDefs. C tells them apart by their `xSFunc`; only the
/// built-in FuncDefs carry `SQLITE_FUNC_INTERNAL`, so the flag and the name identify them.
pub fn is_alter_function(func: &FuncDef) -> bool {
    func.func_flags & SQLITE_FUNC_INTERNAL != 0 && ALTER_FUNCS.iter().any(|n| func.name.eq_ignore_ascii_case(n))
}
