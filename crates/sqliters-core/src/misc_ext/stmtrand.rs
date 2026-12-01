//! ext/misc/stmtrand.c: `stmtrand(SEED)`, a pseudo-random number generator whose sequence
//! restarts with each run of the statement, so its results are repeatable.

use crate::{Connection, FunctionFlags, Result, RuntimeValue, Value};

/// `STMTRAND_KEY`: the statement-wide auxdata key of the generator state.
const STMTRAND_KEY: i64 = -4_418_371;

/// `struct Stmtrand`.
struct Stmtrand {
    x: u32,
    y: u32,
}

/// `stmtrandFunc()`: the first call of a run seeds the generator (SEED, else 0).
fn stmtrand_func(
    args: &[RuntimeValue],
    aux: &mut sqliters_vdbe::function_aux::FunctionAuxData<'_>,
) -> Result<RuntimeValue> {
    if aux.get_keyed::<std::sync::Mutex<Stmtrand>>(STMTRAND_KEY).is_none() {
        let seed = args.first().map_or(0, |a| a.value.to_integer_lossy() as i32 as u32);
        aux.set_keyed(STMTRAND_KEY, std::sync::Mutex::new(Stmtrand { x: seed | 1, y: seed }));
    }
    let Some(state) = aux.get_keyed::<std::sync::Mutex<Stmtrand>>(STMTRAND_KEY) else {
        return Ok(RuntimeValue::null());
    };
    let mut p = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    p.x = (p.x >> 1) ^ ((1u32.wrapping_add(!(p.x & 1))) & 0xd000_0001);
    p.y = p.y.wrapping_mul(1_103_515_245).wrapping_add(12345);
    Ok(RuntimeValue::plain(Value::Integer(i64::from((p.x ^ p.y) & 0x7fff_ffff))))
}

/// `sqlite3_stmtrand_init()`: stmtrand(SEED) and stmtrand().
pub fn register_stmtrand(conn: &Connection) -> Result<()> {
    conn.create_scalar_function_with_aux_data("stmtrand", 1, FunctionFlags::NONE, stmtrand_func)?;
    conn.create_scalar_function_with_aux_data("stmtrand", 0, FunctionFlags::NONE, stmtrand_func)
}
