//! The SQL functions of `analyze.c` that an ANALYZE program calls through `statInitFuncdef`,
//! `statPushFuncdef` and `statGetFuncdef`: `stat_init`, `stat_push` and `stat_get` accumulate
//! the `sqlite_stat1` line and (when built with `stat4` / `SQLITE_ENABLE_STAT4`) the
//! `sqlite_stat4` histogram samples of one index (`sqlite/src/analyze.c:254-925`).

use std::sync::Mutex;

use sqliters_types::{ErrorCode, Result, RuntimeValue, SqliteError, Value};

use crate::vdbemem::Mem;
#[cfg(feature = "stat4")]
use crate::vdbemem::{MEM_INT, MEM_ZERO};

/// `FuncDef.pUserData` of the generator's copies of analyze.c's static FuncDefs. C tells these
/// functions apart by the address of their FuncDef, never by name (an application function
/// named `stat_init` is a different function); the machine checks this value instead.
pub const ANALYZE_STAT_FUNC: i64 = i64::MIN + 0x5354_4154; // "STAT"

/// Tag of the pointer value that carries the `StatAccum` object from `stat_init` to the
/// other two functions (C passes the object's address as a BLOB).
const STAT_ACCUM_TAG: &str = "sqlite3 StatAccum";

/// `SQLITE_STAT4_SAMPLES` (`analyze.c:258`).
#[cfg(feature = "stat4")]
const SQLITE_STAT4_SAMPLES: usize = 24;

/// `STAT_GET_*` parameter constants (`analyze.c:790-794`).
#[cfg(feature = "stat4")]
const STAT_GET_STAT1: i32 = 0;
#[cfg(feature = "stat4")]
const STAT_GET_ROWID: i32 = 1;
#[cfg(feature = "stat4")]
const STAT_GET_NEQ: i32 = 2;
#[cfg(feature = "stat4")]
const STAT_GET_NLT: i32 = 3;

/// `struct StatSample` (`analyze.c:267-281`).
#[cfg(feature = "stat4")]
#[derive(Debug, Clone)]
struct StatSample {
    an_eq: Vec<u64>,
    an_lt: Vec<u64>,
    an_dlt: Vec<u64>,
    /// Key record bytes for WITHOUT ROWID tables (`nRowid > 0`), or `None` for integer rowid.
    a_rowid: Option<Vec<u8>>,
    /// Rowid in main table (`nRowid == 0`).
    i_rowid: i64,
    is_psample: bool,
    i_col: usize,
    i_hash: u32,
}

#[cfg(feature = "stat4")]
impl StatSample {
    fn new(n_col: usize, i_col: usize) -> Self {
        Self {
            an_eq: vec![0; n_col],
            an_lt: vec![0; n_col],
            an_dlt: vec![0; n_col],
            a_rowid: None,
            i_rowid: 0,
            is_psample: false,
            i_col,
            i_hash: 0,
        }
    }
}

/// `struct StatAccum` (`analyze.c:282-302`).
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
    /// `current.anDLt` (when `!stat4`)
    #[cfg(not(feature = "stat4"))]
    an_dlt: Vec<u64>,
    /// `current` sample (`analyze.c:290`)
    #[cfg(feature = "stat4")]
    current: StatSample,
    /// `nPSample`: how often to do a periodic sample (`analyze.c:292`)
    #[cfg(feature = "stat4")]
    n_psample: u64,
    /// `mxSample`: maximum number of samples to accumulate (0 if disabled / nLimit!=0)
    #[cfg(feature = "stat4")]
    mx_sample: usize,
    /// `iPrn`: pseudo-random number used for sampling (`analyze.c:294`)
    #[cfg(feature = "stat4")]
    i_prn: u32,
    /// `aBest`: array of `nCol` best samples (`analyze.c:295`)
    #[cfg(feature = "stat4")]
    a_best: Vec<StatSample>,
    /// `iMin`: index in `a` of entry with minimum score (`analyze.c:296`)
    #[cfg(feature = "stat4")]
    i_min: usize,
    /// `nMaxEqZero`: max leading 0 in `anEq[]` for any `a[]` entry (`analyze.c:298`)
    #[cfg(feature = "stat4")]
    n_max_eq_zero: usize,
    /// `iGet`: index of current sample accessed by `stat_get()` (`analyze.c:299`)
    #[cfg(feature = "stat4")]
    i_get: isize,
    /// `a`: accumulated samples (`0..=mx_sample`, `analyze.c:300`)
    #[cfg(feature = "stat4")]
    a: Vec<StatSample>,
}

/// `sqlite3_value_int()`: the low 32 bits of the integer value.
fn value_int(m: &Mem) -> i32 {
    m.int_value() as i32
}

/// Calls the analyze.c function `name` (`stat_init`, `stat_push`, `stat_get`) with `argv`.
pub(crate) fn call(name: &str, argv: &[Mem], stat4_opt_enabled: bool) -> Result<RuntimeValue> {
    if name.eq_ignore_ascii_case("stat_init") {
        Ok(stat_init(argv, stat4_opt_enabled))
    } else if name.eq_ignore_ascii_case("stat_push") {
        stat_push(argv)
    } else if name.eq_ignore_ascii_case("stat_get") {
        stat_get(argv)
    } else {
        Err(SqliteError::new(ErrorCode::Internal, format!("vdbe: no analyze.c function {name}")))
    }
}

/// `statInit(context, argc, argv)` (`analyze.c:401-492`): implementation of the
/// `stat_init(N,K,C,L)` SQL function.
fn stat_init(argv: &[Mem], stat4_opt_enabled: bool) -> RuntimeValue {
    let n_col = value_int(&argv[0]).max(0) as usize;
    let n_key_col = value_int(&argv[1]).max(0) as usize;
    let n_est = argv[2].int_value() as u64;
    let n_limit = value_int(&argv[3]);

    #[cfg(not(feature = "stat4"))]
    let p = {
        let _ = stat4_opt_enabled;
        StatAccum {
            n_est,
            n_row: 0,
            n_limit,
            n_col,
            n_key_col,
            n_skip_ahead: 0,
            an_dlt: vec![0; n_col],
        }
    };

    #[cfg(feature = "stat4")]
    let p = {
        // analyze.c:414 & 464
        let raw_mx = if stat4_opt_enabled { SQLITE_STAT4_SAMPLES } else { 0 };
        let mx_sample = if n_limit == 0 { raw_mx } else { 0 };
        let (n_psample, i_prn, a_best) = if raw_mx != 0 {
            let n_psample = n_est / (raw_mx as u64 / 3 + 1) + 1;
            // analyze.c:471: exact u32 wrapping arithmetic matching C
            let i_prn = 0x689e_962du32
                .wrapping_mul(n_col as u32)
                ^ 0xd094_4565u32.wrapping_mul(value_int(&argv[2]) as u32);
            let a_best = (0..n_col).map(|i| StatSample::new(n_col, i)).collect();
            (n_psample, i_prn, a_best)
        } else {
            (1, 0, Vec::new())
        };
        StatAccum {
            n_est,
            n_row: 0,
            n_limit,
            n_col,
            n_key_col,
            n_skip_ahead: 0,
            current: StatSample::new(n_col, 0),
            n_psample,
            mx_sample,
            i_prn,
            a_best,
            i_min: 0,
            n_max_eq_zero: 0,
            i_get: -1,
            a: Vec::with_capacity(mx_sample),
        }
    };

    RuntimeValue::with_pointer(STAT_ACCUM_TAG, Mutex::new(p))
}

fn accum(m: &Mem) -> Result<&Mutex<StatAccum>> {
    m.pointer
        .as_ref()
        .and_then(|p| p.downcast_ref::<Mutex<StatAccum>>(STAT_ACCUM_TAG))
        .ok_or_else(|| SqliteError::new(ErrorCode::Internal, "vdbe: stat function without its StatAccum"))
}

/// `sampleIsBetterPost(pAccum, pNew, pOld)` (`analyze.c:525-541`).
#[cfg(feature = "stat4")]
fn sample_is_better_post(n_col: usize, p_new: &StatSample, p_old: &StatSample) -> bool {
    debug_assert_eq!(p_new.i_col, p_old.i_col);
    for i in (p_new.i_col + 1)..n_col {
        if p_new.an_eq[i] > p_old.an_eq[i] {
            return true;
        }
        if p_new.an_eq[i] < p_old.an_eq[i] {
            return false;
        }
    }
    p_new.i_hash > p_old.i_hash
}

/// `sampleIsBetter(pAccum, pNew, pOld)` (`analyze.c:550-567`).
#[cfg(feature = "stat4")]
fn sample_is_better(n_col: usize, p_new: &StatSample, p_old: &StatSample) -> bool {
    let n_eq_new = p_new.an_eq[p_new.i_col];
    let n_eq_old = p_old.an_eq[p_old.i_col];
    debug_assert!(!p_old.is_psample && !p_new.is_psample);
    if n_eq_new > n_eq_old {
        return true;
    }
    if n_eq_new == n_eq_old {
        if p_new.i_col < p_old.i_col {
            return true;
        }
        return p_new.i_col == p_old.i_col && sample_is_better_post(n_col, p_new, p_old);
    }
    false
}

/// `sampleInsert(p, pNew, nEqZero)` (`analyze.c:573-652`).
#[cfg(feature = "stat4")]
fn sample_insert(p: &mut StatAccum, p_new: &StatSample, n_eq_zero: usize) {
    if n_eq_zero > p.n_max_eq_zero {
        p.n_max_eq_zero = n_eq_zero;
    }
    let mut upgraded = false;
    if !p_new.is_psample {
        let mut upgrade_idx: Option<usize> = None;
        debug_assert!(p_new.an_eq[p_new.i_col] > 0);
        for i in (0..p.a.len()).rev() {
            let p_old = &p.a[i];
            if p_old.an_eq[p_new.i_col] == 0 {
                if p_old.is_psample {
                    return;
                }
                debug_assert!(p_old.i_col > p_new.i_col);
                debug_assert!(sample_is_better(p.n_col, p_new, p_old));
                if upgrade_idx.is_none_or(|u| sample_is_better(p.n_col, p_old, &p.a[u])) {
                    upgrade_idx = Some(i);
                }
            }
        }
        if let Some(u) = upgrade_idx {
            let col = p_new.i_col;
            p.a[u].i_col = col;
            p.a[u].an_eq[col] = p_new.an_eq[col];
            upgraded = true;
        }
    }

    if !upgraded {
        if p.a.len() >= p.mx_sample {
            p.a.remove(p.i_min);
        }
        debug_assert!(
            p.a.is_empty()
                || p_new.an_lt[p.n_col - 1] > p.a[p.a.len() - 1].an_lt[p.n_col - 1]
        );
        let mut copy = p_new.clone();
        for x in &mut copy.an_eq[..n_eq_zero] {
            *x = 0;
        }
        p.a.push(copy);
    }

    // find_new_min (analyze.c:640-651)
    if p.a.len() >= p.mx_sample {
        let mut i_min: Option<usize> = None;
        for i in 0..p.mx_sample {
            if p.a[i].is_psample {
                continue;
            }
            if i_min.is_none_or(|m| sample_is_better(p.n_col, &p.a[m], &p.a[i])) {
                i_min = Some(i);
            }
        }
        if let Some(m) = i_min {
            p.i_min = m;
        }
    }
}

/// `samplePushPrevious(p, iChng)` (`analyze.c:661-693`).
#[cfg(feature = "stat4")]
fn sample_push_previous(p: &mut StatAccum, i_chng: usize) {
    for i in (i_chng..p.n_col.saturating_sub(1)).rev() {
        p.a_best[i].an_eq[i] = p.current.an_eq[i];
        let should_insert = p.a.len() < p.mx_sample
            || sample_is_better(p.n_col, &p.a_best[i], &p.a[p.i_min]);
        if should_insert {
            let best = p.a_best[i].clone();
            sample_insert(p, &best, i);
        }
    }

    if i_chng < p.n_max_eq_zero {
        for sample in p.a.iter_mut().rev() {
            for j in i_chng..p.n_col {
                if sample.an_eq[j] == 0 {
                    sample.an_eq[j] = p.current.an_eq[j];
                }
            }
        }
        p.n_max_eq_zero = i_chng;
    }
}

/// `statPush(context, argc, argv)` (`analyze.c:714-780`): implementation of the `stat_push`
/// SQL function (`stat_push(P,C)` or `stat_push(P,C,R)` under STAT4).
fn stat_push(argv: &[Mem]) -> Result<RuntimeValue> {
    let mut p = accum(&argv[0])?
        .lock()
        .map_err(|_| SqliteError::new(ErrorCode::Internal, "vdbe: StatAccum poisoned"))?;
    let i_chng = value_int(&argv[1]).max(0) as usize;

    #[cfg(not(feature = "stat4"))]
    {
        if p.n_row != 0 {
            for i in i_chng..p.n_col {
                p.an_dlt[i] = p.an_dlt[i].wrapping_add(1);
            }
        }
        p.n_row += 1;
        if p.n_limit != 0
            && p.n_row > (p.n_limit as u64).wrapping_mul(u64::from(p.n_skip_ahead) + 1)
        {
            p.n_skip_ahead = p.n_skip_ahead.wrapping_add(1);
            return Ok(RuntimeValue::from(Value::Integer(i64::from(p.an_dlt[0] > 0))));
        }
        Ok(RuntimeValue::from(Value::Null))
    }

    #[cfg(feature = "stat4")]
    {
        if p.n_row == 0 {
            for x in &mut p.current.an_eq {
                *x = 1;
            }
        } else {
            if p.mx_sample != 0 {
                sample_push_previous(&mut p, i_chng);
            }
            for i in 0..i_chng.min(p.n_col) {
                p.current.an_eq[i] = p.current.an_eq[i].wrapping_add(1);
            }
            for i in i_chng..p.n_col {
                p.current.an_dlt[i] = p.current.an_dlt[i].wrapping_add(1);
                if p.mx_sample != 0 {
                    p.current.an_lt[i] = p.current.an_lt[i].wrapping_add(p.current.an_eq[i]);
                }
                p.current.an_eq[i] = 1;
            }
        }
        p.n_row += 1;

        if p.mx_sample != 0 {
            let rowid_arg = &argv[2];
            if rowid_arg.flags & MEM_INT != 0 {
                p.current.a_rowid = None;
                p.current.i_rowid = rowid_arg.i;
            } else {
                let mut buf = rowid_arg.z.clone();
                if rowid_arg.flags & MEM_ZERO != 0 && rowid_arg.n_zero > 0 {
                    buf.resize(buf.len() + rowid_arg.n_zero as usize, 0);
                }
                p.current.a_rowid = Some(buf);
            }
            p.i_prn = p.i_prn.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            p.current.i_hash = p.i_prn;

            let n_lt = p.current.an_lt[p.n_col - 1];
            if (n_lt / p.n_psample) != (n_lt + 1) / p.n_psample {
                p.current.is_psample = true;
                p.current.i_col = 0;
                let cur = p.current.clone();
                let n_eq_zero = p.n_col - 1;
                sample_insert(&mut p, &cur, n_eq_zero);
                p.current.is_psample = false;
            }

            let n_col = p.n_col;
            for i in 0..n_col.saturating_sub(1) {
                p.current.i_col = i;
                if i >= i_chng || sample_is_better_post(n_col, &p.current, &p.a_best[i]) {
                    p.a_best[i] = p.current.clone();
                }
            }
        } else if p.n_limit != 0
            && p.n_row > (p.n_limit as u64).wrapping_mul(u64::from(p.n_skip_ahead) + 1)
        {
            p.n_skip_ahead = p.n_skip_ahead.wrapping_add(1);
            return Ok(RuntimeValue::from(Value::Integer(i64::from(
                p.current.an_dlt[0] > 0,
            ))));
        }
        Ok(RuntimeValue::from(Value::Null))
    }
}

/// `statGet(context, argc, argv)` (`analyze.c:815-922`): returns either the `sqlite_stat1`
/// summary string (`STAT_GET_STAT1`) or (under STAT4) the next `sqlite_stat4` sample rowid
/// or `neq`/`nlt`/`ndlt` space-separated counter string.
fn stat_get(argv: &[Mem]) -> Result<RuntimeValue> {
    #[cfg(feature = "stat4")]
    let mut p = accum(&argv[0])?
        .lock()
        .map_err(|_| SqliteError::new(ErrorCode::Internal, "vdbe: StatAccum poisoned"))?;
    #[cfg(not(feature = "stat4"))]
    let p = accum(&argv[0])?
        .lock()
        .map_err(|_| SqliteError::new(ErrorCode::Internal, "vdbe: StatAccum poisoned"))?;

    #[cfg(feature = "stat4")]
    let e_call = value_int(&argv[1]);

    #[cfg(feature = "stat4")]
    if e_call != STAT_GET_STAT1 {
        if e_call == STAT_GET_ROWID {
            if p.i_get < 0 {
                sample_push_previous(&mut p, 0);
                p.i_get = 0;
            }
            let idx = p.i_get as usize;
            if idx < p.a.len() {
                let s = &p.a[idx];
                return Ok(match &s.a_rowid {
                    None => RuntimeValue::from(Value::Integer(s.i_rowid)),
                    Some(b) => RuntimeValue::from(Value::Blob(b.clone())),
                });
            }
            return Ok(RuntimeValue::from(Value::Null));
        }
        let idx = p.i_get as usize;
        let a_cnt: Vec<u64> = match e_call {
            STAT_GET_NEQ => p.a[idx].an_eq.clone(),
            STAT_GET_NLT => p.a[idx].an_lt.clone(),
            _ => {
                let v = p.a[idx].an_dlt.clone();
                p.i_get += 1;
                v
            }
        };
        let mut s = String::new();
        for (i, &c) in a_cnt.iter().take(p.n_col).enumerate() {
            if i > 0 {
                s.push(' ');
            }
            s.push_str(&c.to_string());
        }
        return Ok(RuntimeValue::from(Value::Text(s)));
    }

    let an_dlt: &[u64] = {
        #[cfg(feature = "stat4")]
        {
            &p.current.an_dlt
        }
        #[cfg(not(feature = "stat4"))]
        {
            &p.an_dlt
        }
    };
    let mut s = (if p.n_skip_ahead != 0 { p.n_est } else { p.n_row }).to_string();
    for i in 0..p.n_key_col {
        let n_distinct = an_dlt.get(i).copied().unwrap_or(0).wrapping_add(1);
        let mut i_val = p.n_row.wrapping_add(n_distinct).wrapping_sub(1) / n_distinct.max(1);
        if i_val == 2 && p.n_row.wrapping_mul(10) <= n_distinct.wrapping_mul(11) {
            i_val = 1;
        }
        s.push(' ');
        s.push_str(&i_val.to_string());
    }
    Ok(RuntimeValue::from(Value::Text(s)))
}
