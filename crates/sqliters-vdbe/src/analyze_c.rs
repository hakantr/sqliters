//! The SQL functions of analyze.c that an ANALYZE program calls through `statInitFuncdef`,
//! `statPushFuncdef` and `statGetFuncdef`, as built without SQLITE_ENABLE_STAT4: `stat_init`,
//! `stat_push` and `stat_get` accumulate the `sqlite_stat1` line of one index.

use std::sync::Mutex;

use sqliters_types::{ErrorCode, Result, RuntimeValue, SqliteError, Value};

use crate::vdbemem::Mem;

/// `FuncDef.pUserData` of the generator's copies of analyze.c's static FuncDefs. C tells these
/// functions apart by the address of their FuncDef, never by name (an application function
/// named `stat_init` is a different function); the machine checks this value instead.
pub const ANALYZE_STAT_FUNC: i64 = i64::MIN + 0x5354_4154; // "STAT"

/// Tag of the pointer value that carries the `StatAccum` object from `stat_init` to the
/// other two functions (C passes the object's address as a BLOB).
const STAT_ACCUM_TAG: &str = "sqlite3 StatAccum";

/// `struct StatAccum` without the STAT4 sample fields.
#[derive(Debug)]
struct StatAccum {
    /// `nEst`: estimated number of rows
    n_est: u64,
    /// `nRow`: number of rows visited so far
    n_row: u64,
    /// `nLimit`: analysis row-scan limit
    n_limit: i32,
    /// `nCol`: number of columns in index + pk/rowid
    n_col: usize,
    /// `nKeyCol`: number of index columns w/o the pk/rowid
    n_key_col: usize,
    /// `nSkipAhead`: number of times of skip-ahead
    n_skip_ahead: u8,
    /// `current.anDLt`
    an_dlt: Vec<u64>,
}

/// `sqlite3_value_int()`: the low 32 bits of the integer value.
fn value_int(m: &Mem) -> i32 {
    m.int_value() as i32
}

/// Calls the analyze.c function `name` (`stat_init`, `stat_push`, `stat_get`) with `argv`.
pub(crate) fn call(name: &str, argv: &[Mem]) -> Result<RuntimeValue> {
    if name.eq_ignore_ascii_case("stat_init") {
        Ok(stat_init(argv))
    } else if name.eq_ignore_ascii_case("stat_push") {
        stat_push(argv)
    } else if name.eq_ignore_ascii_case("stat_get") {
        stat_get(argv)
    } else {
        Err(SqliteError::new(ErrorCode::Internal, format!("vdbe: no analyze.c function {name}")))
    }
}

/// `statInit(context, argc, argv)`: implementation of the stat_init(N,K,C,L) SQL function.
/// The four parameters are N (the number of columns in the index including the rowid / primary
/// key), K (the number of key columns), C (the estimated row count) and L (the analysis limit).
/// The result is the new `StatAccum` object.
fn stat_init(argv: &[Mem]) -> RuntimeValue {
    let n_col = value_int(&argv[0]).max(0) as usize;
    let n_key_col = value_int(&argv[1]).max(0) as usize;
    let p = StatAccum {
        n_est: argv[2].int_value() as u64,
        n_row: 0,
        n_limit: value_int(&argv[3]),
        n_col,
        n_key_col,
        n_skip_ahead: 0,
        an_dlt: vec![0; n_col],
    };
    RuntimeValue::with_pointer(STAT_ACCUM_TAG, Mutex::new(p))
}

fn accum(m: &Mem) -> Result<&Mutex<StatAccum>> {
    m.pointer
        .as_ref()
        .and_then(|p| p.downcast_ref::<Mutex<StatAccum>>(STAT_ACCUM_TAG))
        .ok_or_else(|| SqliteError::new(ErrorCode::Internal, "vdbe: stat function without its StatAccum"))
}

/// `statPush(context, argc, argv)`: implementation of the stat_push SQL function:
/// stat_push(P,C). The P parameter is the `StatAccum` object; C is the index of the left-most
/// column of the index that differs from the previous row (`iChng`). The result is NULL, or,
/// once the analysis limit is passed, an integer telling the program to skip ahead.
fn stat_push(argv: &[Mem]) -> Result<RuntimeValue> {
    let mut p = accum(&argv[0])?.lock().map_err(|_| SqliteError::new(ErrorCode::Internal, "vdbe: StatAccum poisoned"))?;
    let i_chng = value_int(&argv[1]).max(0) as usize;
    if p.n_row != 0 {
        // Update anDLt[] to reflect the values that apply to the current row of the index.
        for i in i_chng..p.n_col {
            p.an_dlt[i] = p.an_dlt[i].wrapping_add(1);
        }
    }
    p.n_row += 1;
    // "if( p->nLimit && p->nRow>(tRowcnt)p->nLimit*(p->nSkipAhead+1) )" (tRowcnt is u64)
    if p.n_limit != 0 && p.n_row > (p.n_limit as u64).wrapping_mul(u64::from(p.n_skip_ahead) + 1) {
        p.n_skip_ahead = p.n_skip_ahead.wrapping_add(1);
        return Ok(RuntimeValue::from(Value::Integer(i64::from(p.an_dlt[0] > 0))));
    }
    Ok(RuntimeValue::from(Value::Null))
}

/// `statGet(context, argc, argv)`: the value to store in the "stat" column of the
/// sqlite_stat1 table for this index: the number of entries in the index, then for each key
/// column the average number of rows matched by an equality query on the index using a key
/// with that many fields - K/D rounded up, kept at 1 when it is between 1.0 and 1.1.
fn stat_get(argv: &[Mem]) -> Result<RuntimeValue> {
    let p = accum(&argv[0])?.lock().map_err(|_| SqliteError::new(ErrorCode::Internal, "vdbe: StatAccum poisoned"))?;
    let mut s = (if p.n_skip_ahead != 0 { p.n_est } else { p.n_row }).to_string();
    for i in 0..p.n_key_col {
        let n_distinct = p.an_dlt.get(i).copied().unwrap_or(0).wrapping_add(1);
        let mut i_val = p.n_row.wrapping_add(n_distinct).wrapping_sub(1) / n_distinct.max(1);
        if i_val == 2 && p.n_row.wrapping_mul(10) <= n_distinct.wrapping_mul(11) {
            i_val = 1;
        }
        s.push(' ');
        s.push_str(&i_val.to_string());
    }
    Ok(RuntimeValue::from(Value::Text(s)))
}
