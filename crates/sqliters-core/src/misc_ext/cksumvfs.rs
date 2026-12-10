//! `ext/misc/cksumvfs.c`: the registration half. The VFS shim itself is
//! [`sqliters_vfs::cksumvfs`]; this module adds `sqlite3_register_cksumvfs()` /
//! `sqlite3_unregister_cksumvfs()` (the `SQLITE_CKSUMVFS_STATIC` entry points) and the
//! `verify_checksum()` SQL function every new connection gets while the shim is registered.

use std::sync::{Arc, OnceLock};

use sqliters_types::{FunctionFlags, RuntimeValue, Value};
use sqliters_vfs::cksumvfs::{CksumVfs, verify_checksum};

use crate::{AutoExtension, Connection};

/// `cksmRegisterFunc`: `verify_checksum(BLOB)`, 0 or 1, NULL unless the argument is a
/// page-sized BLOB (`cksmVerifyFunc`).
fn register_func(db: &Connection) -> sqliters_types::Result<()> {
    db.create_scalar_function(
        "verify_checksum",
        1,
        FunctionFlags::INNOCUOUS | FunctionFlags::DETERMINISTIC,
        |args| {
            Ok(match &args[0].value {
                Value::Blob(b) => verify_checksum(b).map_or_else(RuntimeValue::null, |ok| RuntimeValue::plain(Value::Integer(i64::from(ok)))),
                _ => RuntimeValue::null(),
            })
        },
    )
}

fn auto_ext() -> &'static AutoExtension {
    static EXT: OnceLock<AutoExtension> = OnceLock::new();
    EXT.get_or_init(|| Arc::new(|db: &Connection| register_func(db).map_err(|e| (e.extended_code, Some(e.message)))))
}

/// `sqlite3_register_cksumvfs(0)` (`cksmRegisterVfs`): registers "cksmvfs" as the default VFS over
/// the current default and makes every later connection get `verify_checksum()`.
/// Returns the result code (0 SQLITE_OK).
pub fn sqlite3_register_cksumvfs() -> i32 {
    let Some(orig) = sqliters_vfs::vfs_find(None) else {
        return 1;
    };
    if sqliters_vfs::vfs_find(Some("cksmvfs")).is_some() {
        return 0;
    }
    sqliters_vfs::vfs_register(Arc::new(CksumVfs::new(orig)), true);
    crate::auto_extension(auto_ext())
}

/// `sqlite3_unregister_cksumvfs()`: always SQLITE_OK.
pub fn sqlite3_unregister_cksumvfs() -> i32 {
    if sqliters_vfs::vfs_find(Some("cksmvfs")).is_some() {
        sqliters_vfs::vfs_unregister("cksmvfs");
        crate::cancel_auto_extension(auto_ext());
    }
    0
}
