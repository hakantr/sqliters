//! Re-exports `sqliters_vfs::multiplex` (ported from `sqlite/src/test_multiplex.c`) and wires
//! `multiplex_control()` auto-extension registration for `sqliters-tcltest`.

use std::sync::Arc;

use sqliters_types::{ErrorCode, Result, SqliteError};
use sqliters_vfs::Vfs;
pub use sqliters_vfs::multiplex::{
    MULTIPLEX_CTRL_ENABLE, MULTIPLEX_CTRL_SET_CHUNK_SIZE, MULTIPLEX_CTRL_SET_MAX_CHUNKS,
    MultiplexVfs, control_last_main, current, shutdown,
};

/// `sqlite3_multiplex_initialize()` with `sqlite3_auto_extension(multiplexFuncInit)`.
pub fn initialize(orig: Arc<dyn Vfs>) -> Result<Arc<MultiplexVfs>> {
    let vfs = sqliters_vfs::multiplex::initialize_vfs(orig)?;
    sqliters_core::auto_extension(&func_init_extension());
    Ok(vfs)
}

fn func_init_extension() -> sqliters_core::AutoExtension {
    static EXT: std::sync::OnceLock<sqliters_core::AutoExtension> = std::sync::OnceLock::new();
    Arc::clone(EXT.get_or_init(|| {
        Arc::new(|db: &sqliters_core::Connection| {
            db.create_scalar_function("multiplex_control", 2, sqliters_types::FunctionFlags::NONE, |args| {
                let mut val = args[1].value.to_integer_lossy() as i32;
                let op = match args[0].value.to_integer_lossy() as i32 {
                    1 => MULTIPLEX_CTRL_ENABLE,
                    2 => MULTIPLEX_CTRL_SET_CHUNK_SIZE,
                    3 => MULTIPLEX_CTRL_SET_MAX_CHUNKS,
                    _ => return Err(SqliteError::new(ErrorCode::NotFound, ErrorCode::NotFound.as_str())),
                };
                control_last_main(op, &mut val)?;
                Ok(sqliters_core::RuntimeValue::null())
            })
            .map_err(|e| (e.extended_code, Some(e.message)))
        })
    }))
}
