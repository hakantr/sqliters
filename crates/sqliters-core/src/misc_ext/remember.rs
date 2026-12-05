//! Port of `ext/misc/remember.c`: `remember(V,PTR)` returns the integer V and also stores it
//! in the memory a "carray" pointer designates. testfixture loads it with
//! `load_static_extension db remember`.

use crate::Connection;
use sqliters_types::{FunctionFlags, Result, RuntimeValue, Value};

/// `sqlite3_remember_init()`: `sqlite3_create_function(db, "remember", 2, SQLITE_UTF8, 0,
/// rememberFunc, 0, 0)`.
pub fn register_remember(db: &Connection) -> Result<()> {
    db.create_scalar_function("remember", 2, FunctionFlags::NONE, |args| {
        // rememberFunc()
        let v = args[0].value.to_integer_lossy();
        if let Some(ptr) = args[1].pointer().and_then(|p| p.downcast_ref::<sqliters_types::CarrayMemory>("carray")) {
            ptr.write_i64(v);
        }
        Ok(RuntimeValue::plain(Value::Integer(v)))
    })
}
