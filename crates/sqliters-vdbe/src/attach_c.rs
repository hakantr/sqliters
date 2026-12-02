//! The SQL functions of attach.c that ATTACH and DETACH programs call through the static
//! FuncDefs `attach_func` (`sqlite_attach`) and `detach_func` (`sqlite_detach`).

use crate::vdbemem::{Mem, MEM_BLOB, MEM_INT, MEM_INT_REAL, MEM_NULL, MEM_REAL, MEM_STR};

/// `FuncDef.pUserData` of the generator's copy of `attach_func`. C tells the function apart by
/// the address of its FuncDef, never by name; the machine checks this value instead.
pub const ATTACH_FUNC: i64 = i64::MIN + 0x4154_5441; // "ATTA"
/// `FuncDef.pUserData` of the generator's copy of `detach_func`.
pub const DETACH_FUNC: i64 = i64::MIN + 0x4445_5441; // "DETA"

/// `sqlite3_value_text(argv[i])`: `None` for NULL.
pub(crate) fn value_text(m: &Mem) -> Option<String> {
    if m.flags & MEM_NULL != 0 {
        return None;
    }
    if m.flags & (MEM_STR | MEM_BLOB) == 0 && m.flags & (MEM_INT | MEM_REAL | MEM_INT_REAL) != 0 {
        let mut c = m.clone();
        c.stringify(false);
        return Some(String::from_utf8_lossy(&c.z).into_owned());
    }
    if m.flags & MEM_STR != 0 {
        if let sqliters_types::Value::Text(t) = m.to_value() {
            return Some(t);
        }
    }
    Some(String::from_utf8_lossy(&m.z).into_owned())
}
