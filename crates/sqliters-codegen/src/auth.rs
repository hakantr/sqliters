//! auth.c: the authorizer checks of the code generator (`sqlite3AuthCheck`,
//! `sqlite3AuthReadCol`, `sqlite3AuthRead`, `sqlite3AuthContextPush` / `Pop`). The callback
//! itself is the connection's (`db->xAuth`): [`crate::sqliteint::Host::authorize`].

use sqliters_vdbe::pf;
use crate::consts::PARSE_MODE_NORMAL;
use crate::sqliteint::*;
use crate::tk::{TK_NULL, TK_TRIGGER};

pub const SQLITE_DENY: i32 = 1;
pub const SQLITE_IGNORE: i32 = 2;
pub const SQLITE_AUTH: i32 = 23;

pub const SQLITE_CREATE_INDEX: i32 = 1;
pub const SQLITE_CREATE_TABLE: i32 = 2;
pub const SQLITE_CREATE_TEMP_INDEX: i32 = 3;
pub const SQLITE_CREATE_TEMP_TABLE: i32 = 4;
pub const SQLITE_CREATE_TEMP_TRIGGER: i32 = 5;
pub const SQLITE_CREATE_TEMP_VIEW: i32 = 6;
pub const SQLITE_CREATE_TRIGGER: i32 = 7;
pub const SQLITE_CREATE_VIEW: i32 = 8;
pub const SQLITE_DELETE: i32 = 9;
pub const SQLITE_DROP_INDEX: i32 = 10;
pub const SQLITE_DROP_TABLE: i32 = 11;
pub const SQLITE_DROP_TEMP_INDEX: i32 = 12;
pub const SQLITE_DROP_TEMP_TABLE: i32 = 13;
pub const SQLITE_DROP_TEMP_TRIGGER: i32 = 14;
pub const SQLITE_DROP_TEMP_VIEW: i32 = 15;
pub const SQLITE_DROP_TRIGGER: i32 = 16;
pub const SQLITE_DROP_VIEW: i32 = 17;
pub const SQLITE_INSERT: i32 = 18;
pub const SQLITE_PRAGMA: i32 = 19;
pub const SQLITE_READ: i32 = 20;
pub const SQLITE_SELECT: i32 = 21;
pub const SQLITE_TRANSACTION: i32 = 22;
pub const SQLITE_UPDATE: i32 = 23;
pub const SQLITE_ATTACH: i32 = 24;
pub const SQLITE_DETACH: i32 = 25;
pub const SQLITE_ALTER_TABLE: i32 = 26;
pub const SQLITE_REINDEX: i32 = 27;
pub const SQLITE_ANALYZE: i32 = 28;
pub const SQLITE_CREATE_VTABLE: i32 = 29;
pub const SQLITE_DROP_VTABLE: i32 = 30;
pub const SQLITE_FUNCTION: i32 = 31;
pub const SQLITE_SAVEPOINT: i32 = 32;
pub const SQLITE_RECURSIVE: i32 = 33;

/// `SCHEMA_TABLE(x)`: the legacy name of the schema table of database `x` (1: temp)
pub fn schema_table(x: i32) -> &'static str {
    if x == 1 { "sqlite_temp_master" } else { "sqlite_master" }
}

/// `sqliteAuthBadReturnCode()`: the authorizer returned a value other than SQLITE_OK,
/// SQLITE_IGNORE or SQLITE_DENY.
fn sqlite_auth_bad_return_code(p: &mut Parse) {
    p.error_msg("authorizer malfunction");
    p.rc = SQLITE_ERROR;
}

/// `sqlite3AuthReadCol()`: is reading column `z_col` of table `z_tab` of database `i_db`
/// allowed? SQLITE_IGNORE makes the caller read NULL.
pub fn sqlite3_auth_read_col(p: &mut Parse, z_tab: &str, z_col: &str, i_db: usize) -> i32 {
    let z_db = p.db.a_db[i_db].z_db_s_name.clone();
    if p.db.init_busy {
        return SQLITE_OK;
    }
    let rc = p.db.host.authorize(
        SQLITE_READ,
        Some(z_tab),
        Some(z_col),
        Some(&z_db),
        p.z_auth_context.as_deref(),
    );
    if rc == SQLITE_DENY {
        // auth.c:117-119: sqlite3_mprintf("%s.%s"), sqlite3_mprintf("%s.%z"), sqlite3ErrorMsg("access to %z is prohibited")
        use sqliters_vdbe::printf::sqlite3_mprintf;
        let mut z = sqlite3_mprintf(b"%s.%s", &pf![z_tab, z_col]);
        if p.db.a_db.len() > 2 || i_db != 0 {
            z = sqlite3_mprintf(b"%s.%z", &pf![z_db, z]);
        }
        p.error_msgf("access to %z is prohibited", &pf![z]);
        p.rc = SQLITE_AUTH;
    } else if rc != SQLITE_IGNORE && rc != SQLITE_OK {
        sqlite_auth_bad_return_code(p);
    }
    rc
}

/// `sqlite3AuthRead()`: the authorizer check of an expression that reads a column (TK_COLUMN
/// or TK_TRIGGER) of a table of `tab_list`; an SQLITE_IGNORE answer turns it into a NULL.
/// `i_db` is `sqlite3SchemaToIndex(db, pSchema)`, negative for a subquery or other
/// temporary table.
pub fn sqlite3_auth_read(p: &mut Parse, e: ExprId, i_db: i32, tab_list: SrcListId) {
    if i_db < 0 {
        // An attempt to read a column out of a subquery or other temporary table.
        return;
    }
    let tab = if p.e(e).op == TK_TRIGGER as u8 {
        p.p_trigger_tab
    } else {
        let mut found = TableId::NULL;
        if tab_list.nn() {
            let i_table = p.e(e).i_table;
            for item in &p.src(tab_list).a {
                if item.i_cursor == i_table {
                    found = item.p_s_tab;
                    break;
                }
            }
        }
        found
    };
    if !tab.nn() {
        return;
    }
    let i_col = p.e(e).i_column;
    let z_col = {
        let t = p.tab(tab);
        if i_col >= 0 {
            t.a_col[i_col as usize].z_cn_name.clone()
        } else if t.i_p_key >= 0 {
            t.a_col[t.i_p_key as usize].z_cn_name.clone()
        } else {
            "ROWID".to_owned()
        }
    };
    let z_tab = p.tab(tab).z_name.clone();
    if sqlite3_auth_read_col(p, &z_tab, &z_col, i_db as usize) == SQLITE_IGNORE {
        p.em(e).op = TK_NULL as u8;
    }
}

/// `realAuthCheck()`
fn real_auth_check(
    p: &mut Parse,
    code: i32,
    z_arg1: Option<&str>,
    z_arg2: Option<&str>,
    z_arg3: Option<&str>,
) -> i32 {
    // "Don't do any authorization checks if the database is initializing or if the parser is
    // being invoked from within sqlite3_declare_vtab."
    if p.e_parse_mode != PARSE_MODE_NORMAL as u8 {
        return SQLITE_OK;
    }
    let mut rc = p.db.host.authorize(code, z_arg1, z_arg2, z_arg3, p.z_auth_context.as_deref());
    // auth.c:229 (trunk 974f0c6): there is no way to leave out just part of a query,
    // so treat SQLITE_IGNORE on a SELECT as SQLITE_DENY.
    if rc == SQLITE_IGNORE && code == SQLITE_SELECT {
        rc = SQLITE_DENY;
    }
    if rc == SQLITE_DENY {
        p.error_msg("not authorized");
        p.rc = SQLITE_AUTH;
    } else if rc != SQLITE_OK && rc != SQLITE_IGNORE {
        rc = SQLITE_DENY;
        sqlite_auth_bad_return_code(p);
    }
    rc
}

/// `sqlite3AuthCheck()`: SQLITE_OK when the action is allowed (or nothing is checked),
/// SQLITE_DENY (an error was left in `p`) or SQLITE_IGNORE.
pub fn sqlite3_auth_check(
    p: &mut Parse,
    code: i32,
    z_arg1: Option<&str>,
    z_arg2: Option<&str>,
    z_arg3: Option<&str>,
) -> i32 {
    if p.db.x_auth && !p.db.init_busy {
        real_auth_check(p, code, z_arg1, z_arg2, z_arg3)
    } else {
        SQLITE_OK
    }
}

/// `sqlite3AuthContextPush()`: `z_context` becomes the sixth argument of the callback; the
/// previous one is returned for [`sqlite3_auth_context_pop`].
pub fn sqlite3_auth_context_push(p: &mut Parse, z_context: Option<&str>) -> Option<String> {
    std::mem::replace(&mut p.z_auth_context, z_context.map(str::to_owned))
}

/// `sqlite3AuthContextPop()`
pub fn sqlite3_auth_context_pop(p: &mut Parse, saved: Option<String>) {
    p.z_auth_context = saved;
}

/// `authFunctions()`: the walker callback of [`sqlite3_func_auth`].
fn auth_functions(p: &mut Parse, _w: &mut Walker, e: ExprId) -> i32 {
    if p.e(e).op == crate::tk::TK_FUNCTION as u8 {
        let z = p.e(e).tok().to_owned();
        let rc = sqlite3_auth_check(p, SQLITE_FUNCTION, None, Some(&z), None);
        if rc != SQLITE_OK {
            p.error_msgf_expr("not authorized to use function: %s", &pf![z], e);
            return crate::consts::WRC_Abort;
        }
    }
    crate::consts::WRC_Continue
}

/// `sqlite3FuncAuth()`: send each function of `e` to the authorizer; an unauthorized one is
/// an error.
pub fn sqlite3_func_auth(p: &mut Parse, e: ExprId) {
    let mut w = Walker { x_expr_callback: Some(auth_functions), ..Walker::default() };
    crate::walker::sqlite3_walk_expr(p, &mut w, e);
}

/// `sqlite3ColumnExprAuth()`: [`crate::build_tab::sqlite3_column_expr`], and with an
/// authorizer the check of the functions the expression (a DEFAULT clause) uses.
pub fn sqlite3_column_expr_auth(p: &mut Parse, tab: TableId, i_col: usize) -> ExprId {
    let e = crate::build_tab::sqlite3_column_expr(p, tab, i_col);
    if p.db.x_auth && e.nn() {
        sqlite3_func_auth(p, e);
    }
    e
}
