//! Port of `ext/misc/tryeval.c`: `tryeval(SQL...)` and `expire(V[,N])`. Shared by the shell
//! (which builds it in) and testfixture (`load_static_extension db tryeval`).

use crate::Connection;
use sqliters_types::{ErrorCode, FunctionFlags, Result, RuntimeValue, SqliteError, Value};

/// ext/misc/tryeval.c: `tryeval(SQL...)` and `expire(V[,N])`.
pub fn register_tryeval(db: &Connection) -> Result<()> {
    // tryeval.c (C 2cb96ee): the nesting depth is kept per connection (the C code keeps it in
    // the connection's client data "tryeval-extension-depth"); deeper than 10 is an error.
    let depth = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    db.register_scoped_scalar_function("tryeval", -1, FunctionFlags::NONE, move |args, mut sql| {
        use std::sync::atomic::Ordering::Relaxed;
        let prior = depth.load(Relaxed);
        if prior + 1 > 10 {
            return Err(SqliteError::new(ErrorCode::Error, "tryeval() nested too deep"));
        }
        depth.store(prior + 1, Relaxed);
        let res = (|| {
        let mut b_fail = false;
        let mut prep_flags = 0u32;
        let Some(sql) = sql.as_mut() else { return Ok(RuntimeValue::null()) };
        for a in args {
            if matches!(a.value, Value::Null) {
                continue;
            }
            let z_sql = a.value.to_text_lossy();
            if z_sql == "FAIL" {
                b_fail = true;
                continue;
            }
            if z_sql == "NOVTAB" {
                prep_flags |= crate::SQLITE_PREPARE_NO_VTAB;
                continue;
            }
            match sql.run_one_flags(&z_sql, prep_flags) {
                Ok(q) => {
                    let first = q.rows.iter().find_map(|row| row.get(0).filter(|v| !matches!(v, Value::Null)));
                    if let Some(v) = first {
                        return Ok(RuntimeValue::plain(v.clone()));
                    }
                    if b_fail && let Some(e) = q.step_error {
                        return Err(e);
                    }
                }
                Err(e) => {
                    if b_fail {
                        return Err(e);
                    }
                }
            }
        }
        Ok(RuntimeValue::null())
        })();
        depth.store(prior, Relaxed);
        res
    })?;
    // (SQLITE_TESTCTRL_EXPIRE_STMTS is not available: the argument is returned as is.)
    for n_arg in [1, 2] {
        db.create_scalar_function("expire", n_arg, FunctionFlags::DETERMINISTIC, |args| Ok(args[0].clone()))?;
    }
    Ok(())
}
