//! func.c's `SQLITE_ENABLE_PERCENTILE` section: median(Y), percentile(Y,P),
//! percentile_cont(Y,P) and percentile_disc(Y,P), usable as aggregates and window functions.
//! The reference CLI is built without them; the test fixture (built with the option) registers
//! them on its connections.

use crate::execution_context::WindowAggregateInstance;
use crate::{FunctionFlags, Result, RuntimeValue, SqliteError, Value};
use sqliters_types::ErrorCode;

/// struct Percentile: the Y values (kept sorted once a window inverse needs it) and the
/// fraction P (0.0 to 1.0) of the first row.
struct Percentile {
    name: &'static str,
    /// user data: bit 1 = discrete (percentile_disc), bit 2 = P is 0..100 (percentile)
    settings: u8,
    a: Vec<f64>,
    allocated: bool,
    sorted: bool,
    keep_sorted: bool,
    pct: Option<f64>,
}

fn percent_error(name: &str, msg: String) -> SqliteError {
    SqliteError::new(ErrorCode::Error, msg.replace("%s()", &format!("{name}()")))
}

/// sqlite3_value_numeric_type: INTEGER / FLOAT, a text that looks like a number counts.
fn numeric(v: &Value) -> Option<f64> {
    match v {
        Value::Integer(i) => Some(*i as f64),
        Value::Real(r) => Some(*r),
        Value::Text(t) => {
            let t = t.trim();
            t.parse::<i64>().map(|i| i as f64).ok().or_else(|| t.parse::<f64>().ok().filter(|f| !f.is_nan()))
        }
        _ => None,
    }
}

impl Percentile {
    /// percentBinarySearch over the sorted values.
    fn search(&self, y: f64, exact: bool) -> Option<usize> {
        let (mut first, mut last) = (0i64, self.a.len() as i64 - 1);
        while last >= first {
            let mid = (first + last) / 2;
            let x = self.a[mid as usize];
            if x < y {
                first = mid + 1;
            } else if x > y {
                last = mid - 1;
            } else {
                return Some(mid as usize);
            }
        }
        if exact { None } else { Some(first as usize) }
    }

    /// percentCompute: the result of the current values (NULL when there are none).
    fn compute(&self) -> RuntimeValue {
        if !self.allocated || self.a.is_empty() {
            return RuntimeValue::plain(Value::Null);
        }
        let mut a = self.a.clone();
        if !self.sorted {
            a.sort_by(|x, y| x.partial_cmp(y).unwrap_or(std::cmp::Ordering::Equal));
        }
        let pct = self.pct.unwrap_or(0.0);
        let ix = pct * (a.len() - 1) as f64;
        let i1 = ix as usize;
        let vx = if self.settings & 1 != 0 {
            a[i1]
        } else {
            let i2 = if ix == i1 as f64 || i1 == a.len() - 1 { i1 } else { i1 + 1 };
            // (trunk 27eb88c) "if( i1==i2 ){ vx = p->a[i1]; }else{ double f = ix - (double)i1;
            // vx = (1.0-f)*p->a[i1] + f*p->a[i2]; }": no v2-v1 difference that can overflow
            if i1 == i2 {
                a[i1]
            } else {
                let f = ix - i1 as f64;
                (1.0 - f) * a[i1] + f * a[i2]
            }
        };
        RuntimeValue::plain(Value::Real(vx))
    }
}

impl WindowAggregateInstance for Percentile {
    /// percentStep
    fn step(&mut self, args: &[RuntimeValue]) -> Result<()> {
        let pct = if args.len() == 1 {
            0.5
        } else {
            let mx = if self.settings & 2 != 0 { 100.0 } else { 1.0 };
            let p = numeric(&args[1].value).map(|v| v / mx);
            match p {
                Some(p) if (0.0..=1.0).contains(&p) => p,
                _ => {
                    return Err(percent_error(
                        self.name,
                        format!("the fraction argument to %s() is not between 0.0 and {mx:.1}"),
                    ));
                }
            }
        };
        self.allocated = true;
        match self.pct {
            None => self.pct = Some(pct),
            Some(prev) => {
                // func.c:2598 (trunk 8822306): 1e-5 tolerance (was 1e-3)
                let d = prev - pct;
                if !(-0.00001..=0.00001).contains(&d) {
                    return Err(percent_error(
                        self.name,
                        "the fraction argument to %s() is not the same for all input rows".to_owned(),
                    ));
                }
            }
        }
        let y = match &args[0].value {
            Value::Null => return Ok(()),
            Value::Integer(i) => *i as f64,
            Value::Real(r) => *r,
            _ => return Err(percent_error(self.name, "input to %s() is not numeric".to_owned())),
        };
        if y.is_infinite() || y.is_nan() {
            return Err(percent_error(self.name, "Inf input to %s()".to_owned()));
        }
        if self.a.is_empty() {
            self.a.push(y);
            self.sorted = true;
        } else if !self.sorted || y >= self.a[self.a.len() - 1] {
            self.a.push(y);
        } else if self.keep_sorted {
            let i = self.search(y, false).unwrap_or(self.a.len());
            self.a.insert(i, y);
        } else {
            self.a.push(y);
            self.sorted = false;
        }
        Ok(())
    }

    /// percentValue
    fn value(&self) -> Result<RuntimeValue> {
        Ok(self.compute())
    }

    /// percentInverse
    fn inverse(&mut self, args: &[RuntimeValue]) -> Result<()> {
        let y = match &args[0].value {
            Value::Integer(i) => *i as f64,
            Value::Real(r) => *r,
            _ => return Ok(()),
        };
        if y.is_infinite() || y.is_nan() {
            return Ok(());
        }
        if !self.sorted {
            self.a.sort_by(|x, y| x.partial_cmp(y).unwrap_or(std::cmp::Ordering::Equal));
            self.sorted = true;
        }
        self.keep_sorted = true;
        if let Some(i) = self.search(y, true) {
            self.a.remove(i);
        }
        Ok(())
    }

    /// percentFinal
    fn finalize(&mut self) -> Result<RuntimeValue> {
        Ok(self.compute())
    }
}

/// Registers median, percentile, percentile_cont and percentile_disc (WAGGREGATE with
/// SQLITE_INNOCUOUS|SQLITE_SELFORDER1) on `functions`.
pub(crate) fn register(functions: &mut crate::FunctionRegistry) {
    for (name, arity, settings) in [
        ("median", 1usize, 0u8),
        ("percentile", 2, 2),
        ("percentile_cont", 2, 0),
        ("percentile_disc", 2, 1),
    ] {
        functions.register_window_aggregate(
            name,
            Some(arity),
            FunctionFlags::INNOCUOUS | FunctionFlags::SELF_ORDER1,
            true,
            true,
            move || {
                Box::new(Percentile {
                    name,
                    settings,
                    a: Vec::new(),
                    allocated: false,
                    sorted: false,
                    keep_sorted: false,
                    pct: None,
                })
            },
        );
    }
    for name in ["median", "percentile", "percentile_cont", "percentile_disc"] {
        functions.mark_builtin_tier(name);
    }
}

#[cfg(all(test, feature = "ordered-set-aggregates"))]
mod tests {
    use crate::Connection;
    use sqliters_types::Value;

    #[test]
    fn ordered_set_aggregates_within_group_and_errors() {
        let conn = Connection::open_in_memory().expect("open");
        conn.register_percentile_functions().expect("register percentile");
        conn.execute_batch(
            "CREATE TABLE t1(x);
             INSERT INTO t1 VALUES(1),(4),(6),(7),(8),(9),(11),(11),(11);",
        )
        .expect("schema");

        let res = conn
            .query(
                "SELECT percentile(50) WITHIN GROUP (ORDER BY x),
                        percentile_cont(0.5) WITHIN GROUP (ORDER BY x),
                        percentile_disc(0.5) WITHIN GROUP (ORDER BY x),
                        median() WITHIN GROUP (ORDER BY x)
                 FROM t1",
                &[],
            )
            .expect("within group query");
        assert_eq!(res.rows[0][0], Value::Real(8.0));
        assert_eq!(res.rows[0][1], Value::Real(8.0));
        assert_eq!(res.rows[0][2], Value::Real(8.0));
        assert_eq!(res.rows[0][3], Value::Real(8.0));

        // Non-ordered-set aggregate rejected (parse.y:1295)
        let err = conn
            .query("SELECT sum(50) WITHIN GROUP (ORDER BY x) FROM t1", &[])
            .expect_err("sum is not ordered-set");
        assert_eq!(err.message, "sum() is not an ordered-set aggregate");

        // DISTINCT rejected on ordered-set aggregate (parse.y:1297)
        let err = conn
            .query("SELECT percentile(DISTINCT 50) WITHIN GROUP (ORDER BY x) FROM t1", &[])
            .expect_err("distinct disallowed");
        assert_eq!(err.message, "DISTINCT not allowed on ordered-set aggregate percentile()");

        // compile_options reports ENABLE_ORDERED_SET_AGGREGATES
        let opt = conn
            .query("SELECT sqlite_compileoption_used('ENABLE_ORDERED_SET_AGGREGATES')", &[])
            .expect("compileoption");
        assert_eq!(opt.rows[0][0], Value::Integer(1));
    }
}
