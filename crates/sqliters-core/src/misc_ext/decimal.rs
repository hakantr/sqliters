//! Port of `ext/misc/decimal.c` (SQLite 3.54.1): arbitrary-precision decimal math, the
//! `decimal_sum` window aggregate and the `decimal` collation. The SQLite shell registers it on
//! every connection (`sqlite3_decimal_init` in `open_db()`), testfixture through
//! `load_static_extension`.

use std::cmp::Ordering;

use sqliters_types::{ErrorCode, Result, RuntimeValue, SqliteError, Value};

use crate::Connection;
use crate::execution_context::WindowAggregateInstance;
use sqliters_types::FunctionFlags;

/// `SQLITE_DECIMAL_MAX_DIGIT`
const MAX_DIGIT: i64 = 10_000_000;

/// `struct Decimal`
#[derive(Clone, Default)]
struct Decimal {
    /// 0 for positive, 1 for negative
    sign: bool,
    /// True if an OOM is encountered
    oom: bool,
    /// True if holds a NULL rather than a number
    is_null: bool,
    /// True upon initialization
    is_init: bool,
    /// Number of digits to the right of the decimal point
    n_frac: i32,
    /// Array of digits, most significant first (`nDigit == a.len()`)
    a: Vec<i8>,
}

impl Decimal {
    fn n_digit(&self) -> i32 {
        self.a.len() as i32
    }
}

fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// `decimalNewFromText()`: `None` on any kind of error.
fn decimal_new_from_text(z: &[u8]) -> Option<Decimal> {
    let n = z.len();
    let mut p = Decimal { is_init: true, ..Decimal::default() };
    let mut i = 0;
    let mut i_exp: i64 = 0;
    let mut n_frac_mark: i32 = 0;
    while i < n && is_space(z[i]) {
        i += 1;
    }
    if i < n && z[i] == b'-' {
        p.sign = true;
        i += 1;
    } else if i < n && z[i] == b'+' {
        i += 1;
    }
    while i < n && z[i] == b'0' {
        i += 1;
    }
    while i < n {
        let c = z[i];
        if c.is_ascii_digit() {
            p.a.push((c - b'0') as i8);
        } else if c == b'.' {
            n_frac_mark = p.n_digit() + 1;
        } else if c == b'e' || c == b'E' {
            let mut j = i + 1;
            let mut neg = false;
            if j >= n {
                break;
            }
            if z[j] == b'-' {
                neg = true;
                j += 1;
            } else if z[j] == b'+' {
                j += 1;
            }
            while j < n && i_exp < 1_000_000 {
                if z[j].is_ascii_digit() {
                    i_exp = i_exp * 10 + i64::from(z[j] - b'0');
                }
                j += 1;
            }
            if neg {
                i_exp = -i_exp;
            }
            break;
        }
        i += 1;
    }
    p.n_frac = n_frac_mark;
    if p.n_frac != 0 {
        p.n_frac = p.n_digit() - (p.n_frac - 1);
    }
    if i_exp > 0 {
        if p.n_frac > 0 {
            if i_exp <= i64::from(p.n_frac) {
                p.n_frac -= i_exp as i32;
                i_exp = 0;
            } else {
                i_exp -= i64::from(p.n_frac);
                p.n_frac = 0;
            }
        }
        if i_exp > 0 {
            if i64::from(p.n_digit()) + i_exp + 1 > MAX_DIGIT * 2 {
                return None;
            }
            p.a.resize(p.a.len() + i_exp as usize, 0);
        }
    } else if i_exp < 0 {
        let mut i_exp = -i_exp;
        let n_extra = i64::from(p.n_digit() - p.n_frac - 1);
        if n_extra != 0 {
            if n_extra >= i_exp {
                p.n_frac += i_exp as i32;
                i_exp = 0;
            } else {
                i_exp -= n_extra;
                p.n_frac = p.n_digit() - 1;
            }
        }
        if i_exp > 0 {
            if i64::from(p.n_digit()) + i_exp + 1 > MAX_DIGIT * 2 {
                return None;
            }
            let mut a = vec![0i8; i_exp as usize];
            a.extend_from_slice(&p.a);
            p.a = a;
            p.n_frac += i_exp as i32;
        }
    }
    if p.sign && p.a.iter().all(|&d| d == 0) {
        p.sign = false;
    }
    if i64::from(p.n_digit()) > MAX_DIGIT {
        return None;
    }
    Some(p)
}

/// The bytes `sqlite3_value_text()` gives for `v`.
fn value_text(v: &RuntimeValue) -> Vec<u8> {
    if let Some(raw) = v.raw_utf8_text() {
        return raw.to_vec();
    }
    match &v.value {
        Value::Text(s) => s.as_bytes().to_vec(),
        Value::Blob(b) => b.clone(),
        Value::Null => Vec::new(),
        other => other.to_text_lossy().into_bytes(),
    }
}

/// Result of `decimal_new()`: a number, NULL (no object), or an OOM reported on the context.
enum NewDecimal {
    Some(Decimal),
    None,
}

/// `decimal_new(pCtx, pIn, bTextOnly)`; `Err` is `sqlite3_result_error_nomem`.
fn decimal_new(v: &RuntimeValue, text_only: bool) -> Result<NewDecimal> {
    let mut e_type = match &v.value {
        Value::Null => 5,
        Value::Integer(_) => 1,
        Value::Real(_) => 2,
        Value::Text(_) | Value::RawText(_) => 3,
        Value::Blob(_) => 4,
    };
    if text_only && (e_type == 2 || e_type == 4) {
        e_type = 3;
    }
    Ok(match e_type {
        1 | 3 => match decimal_new_from_text(&value_text(v)) {
            Some(p) => NewDecimal::Some(p),
            None => return Err(nomem()),
        },
        2 => decimal_from_double(v.value.to_real_lossy()).map_or(NewDecimal::None, NewDecimal::Some),
        4 => match &v.value {
            Value::Blob(b) if b.len() == 8 => {
                let bits = b.iter().fold(0u64, |acc, &x| (acc << 8) | u64::from(x));
                decimal_from_double(f64::from_bits(bits)).map_or(NewDecimal::None, NewDecimal::Some)
            }
            _ => NewDecimal::None,
        },
        _ => NewDecimal::None,
    })
}

fn nomem() -> SqliteError {
    SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str())
}

/// `decimal_result()`
fn decimal_result(p: Option<&mut Decimal>) -> Result<RuntimeValue> {
    let Some(p) = p.filter(|p| !p.oom) else {
        return Err(nomem());
    };
    if p.is_null {
        return Ok(RuntimeValue::null());
    }
    let mut z = String::with_capacity(p.a.len() + 8);
    // (trunk a315fb4) "if( p->sign ){ for(i=0; i<p->nDigit && p->a[i]==0; i++){}
    // if( i==p->nDigit ) p->sign = 0; }": no "-0"
    if p.sign && p.a.iter().all(|&d| d == 0) {
        p.sign = false;
    }
    if p.sign {
        z.push('-');
    }
    let mut n = p.n_digit() - p.n_frac;
    if n <= 0 {
        z.push('0');
    }
    let mut j = 0usize;
    while n > 1 && p.a[j] == 0 {
        j += 1;
        n -= 1;
    }
    while n > 0 {
        z.push((b'0' + p.a[j] as u8) as char);
        j += 1;
        n -= 1;
    }
    if p.n_frac != 0 {
        z.push('.');
        loop {
            z.push((b'0' + p.a[j] as u8) as char);
            j += 1;
            if j >= p.a.len() {
                break;
            }
        }
    }
    Ok(RuntimeValue::plain(Value::Text(z)))
}

/// `decimal_round()`: round to N significant digits.
fn decimal_round(p: &mut Decimal, n: i32) {
    if n < 1 || p.n_digit() <= n {
        return;
    }
    let n_zero = p.a.iter().take_while(|&&d| d == 0).count() as i32;
    let n = n + n_zero;
    if p.n_digit() <= n {
        return;
    }
    let n = n as usize;
    if p.a[n] >= 5 {
        if p.a[..n].iter().all(|&d| d == 9) {
            let (nd, nf) = (p.n_digit() + 1, p.n_frac);
            decimal_expand(p, nd, nf);
            if p.oom {
                return;
            }
        }
        p.a[n - 1] += 1;
        let mut i = n - 1;
        while i > 0 && p.a[i] > 9 {
            p.a[i] = 0;
            p.a[i - 1] += 1;
            i -= 1;
        }
    }
    for d in &mut p.a[n..] {
        *d = 0;
    }
}

/// `decimal_result_sci()`: '%+#e'-like with leading and trailing zeros omitted.
fn decimal_result_sci(p: Option<&Decimal>, n: i32) -> Result<RuntimeValue> {
    let Some(p) = p.filter(|p| !p.oom) else {
        return Err(nomem());
    };
    if p.is_null {
        return Ok(RuntimeValue::null());
    }
    let n = n.max(0);
    let mut n_digit = p.n_digit();
    while n_digit > n && p.a[(n_digit - 1) as usize] == 0 {
        n_digit -= 1;
    }
    let mut n_zero = 0;
    while n_zero < n_digit && p.a[n_zero as usize] == 0 {
        n_zero += 1;
    }
    let mut n_frac = p.n_frac + (n_digit - p.n_digit());
    n_digit -= n_zero;
    let zero = [0i8];
    let a: &[i8] = if n_digit == 0 {
        n_digit = 1;
        n_frac = 0;
        &zero
    } else {
        &p.a[n_zero as usize..]
    };
    let mut z = String::with_capacity(n_digit as usize + 20);
    z.push(if p.sign && n_digit > 0 { '-' } else { '+' });
    z.push((b'0' + a[0] as u8) as char);
    z.push('.');
    if n_digit == 1 {
        z.push('0');
    } else {
        for &d in &a[1..n_digit as usize] {
            z.push((b'0' + d as u8) as char);
        }
    }
    let exp = n_digit - n_frac - 1;
    // sqlite3_snprintf("e%+03d")
    let sign = if exp < 0 { '-' } else { '+' };
    z.push('e');
    z.push(sign);
    z.push_str(&format!("{:02}", exp.unsigned_abs()));
    Ok(RuntimeValue::plain(Value::Text(z)))
}

/// `decimal_cmp()`: both operands are non-NULL numbers.
fn decimal_cmp(pa: &mut Decimal, pb: &mut Decimal) -> i32 {
    while pa.n_frac > 0 && pa.a.last() == Some(&0) {
        pa.a.pop();
        pa.n_frac -= 1;
    }
    while pb.n_frac > 0 && pb.a.last() == Some(&0) {
        pb.a.pop();
        pb.n_frac -= 1;
    }
    if pa.sign != pb.sign {
        return if pa.sign { -1 } else { 1 };
    }
    let (pa, pb) = if pa.sign { (&*pb, &*pa) } else { (&*pa, &*pb) };
    // (trunk a315fb4) leading zeros of the integer part are not significant
    let mut i_a = 0;
    while i_a < pa.n_digit() - pa.n_frac && pa.a[i_a as usize] == 0 {
        i_a += 1;
    }
    let mut i_b = 0;
    while i_b < pb.n_digit() - pb.n_frac && pb.a[i_b as usize] == 0 {
        i_b += 1;
    }
    let n_a_sig = pa.n_digit() - pa.n_frac - i_a;
    let n_b_sig = pb.n_digit() - pb.n_frac - i_b;
    if n_a_sig != n_b_sig {
        return n_a_sig - n_b_sig;
    }
    let a = &pa.a[i_a as usize..];
    let b = &pb.a[i_b as usize..];
    let n = a.len().min(b.len());
    match a[..n].cmp(&b[..n]) {
        Ordering::Less => -1,
        Ordering::Greater => 1,
        Ordering::Equal => a.len() as i32 - b.len() as i32,
    }
}

/// `decimal_expand()`: at least nDigit digits and nFrac digits after the point.
fn decimal_expand(p: &mut Decimal, n_digit: i32, n_frac: i32) {
    let n_add_frac = n_frac - p.n_frac;
    let n_add_sig = (n_digit - p.n_digit()) - n_add_frac;
    if n_add_frac == 0 && n_add_sig == 0 {
        return;
    }
    if i64::from(n_digit) + 1 > MAX_DIGIT {
        p.oom = true;
        return;
    }
    if n_add_sig > 0 {
        let mut a = vec![0i8; n_add_sig as usize];
        a.extend_from_slice(&p.a);
        p.a = a;
    }
    if n_add_frac > 0 {
        p.a.resize(p.a.len() + n_add_frac as usize, 0);
        p.n_frac += n_add_frac;
    }
}

/// `decimal_add()`: A := A + B.
fn decimal_add(pa: Option<&mut Decimal>, pb: Option<&mut Decimal>) {
    let Some(pa) = pa else { return };
    let Some(pb) = pb.filter(|pb| !pb.oom && !pa.oom) else {
        pa.oom = true;
        return;
    };
    if pa.is_null || pb.is_null {
        pa.is_null = true;
        return;
    }
    let mut n_sig = pa.n_digit() - pa.n_frac;
    if n_sig != 0 && pa.a[0] == 0 {
        n_sig -= 1;
    }
    if n_sig < pb.n_digit() - pb.n_frac {
        n_sig = pb.n_digit() - pb.n_frac;
    }
    let n_frac = pa.n_frac.max(pb.n_frac);
    let n_digit = n_sig + n_frac + 1;
    decimal_expand(pa, n_digit, n_frac);
    decimal_expand(pb, n_digit, n_frac);
    if pa.oom || pb.oom {
        pa.oom = true;
        return;
    }
    let nd = n_digit as usize;
    if pa.sign == pb.sign {
        let mut carry = 0;
        for i in (0..nd).rev() {
            let x = pa.a[i] + pb.a[i] + carry;
            if x >= 10 {
                carry = 1;
                pa.a[i] = x - 10;
            } else {
                carry = 0;
                pa.a[i] = x;
            }
        }
    } else {
        let (a_a, a_b): (Vec<i8>, Vec<i8>) = if pa.a[..nd] < pb.a[..nd] {
            pa.sign = !pa.sign;
            (pb.a[..nd].to_vec(), pa.a[..nd].to_vec())
        } else {
            (pa.a[..nd].to_vec(), pb.a[..nd].to_vec())
        };
        let mut borrow = 0;
        for i in (0..nd).rev() {
            let x = a_a[i] - a_b[i] - borrow;
            if x < 0 {
                pa.a[i] = x + 10;
                borrow = 1;
            } else {
                pa.a[i] = x;
                borrow = 0;
            }
        }
    }
}

/// `decimalMul()`: A := A * B, keeping every fractional digit (trailing zeros dropped down
/// to the smaller input's number of fractional digits).
fn decimal_mul(pa: &mut Decimal, pb: &Decimal) {
    if pa.oom || pa.is_null || pb.oom || pb.is_null {
        return;
    }
    let sum_digit = i64::from(pa.n_digit()) + i64::from(pb.n_digit()) + 2;
    if sum_digit > MAX_DIGIT {
        pa.oom = true;
        return;
    }
    let mut acc = vec![0i32; sum_digit as usize];
    let min_frac = pa.n_frac.min(pb.n_frac);
    for i in (0..pa.a.len()).rev() {
        let f = i32::from(pa.a[i]);
        let mut carry = 0;
        // for(j=pB->nDigit-1, k=i+j+3; j>=0; j--, k--)
        let mut k = i + pb.a.len() + 2;
        for j in (0..pb.a.len()).rev() {
            let x = acc[k] + f * i32::from(pb.a[j]) + carry;
            acc[k] = x % 10;
            carry = x / 10;
            k -= 1;
        }
        let x = acc[k] + carry;
        acc[k] = x % 10;
        acc[k - 1] += x / 10;
    }
    pa.a = acc.into_iter().map(|d| d as i8).collect();
    pa.n_frac += pb.n_frac;
    pa.sign ^= pb.sign;
    while pa.n_frac > min_frac && pa.a.last() == Some(&0) {
        pa.n_frac -= 1;
        pa.a.pop();
    }
}

/// `decimalPow2()`: an integer power of 2.
fn decimal_pow2(n: i32) -> Option<Decimal> {
    if !(-20000..=20000).contains(&n) {
        return None;
    }
    let mut pa = decimal_new_from_text(b"1.0")?;
    if n == 0 {
        return Some(pa);
    }
    let (mut n, mut px) = if n > 0 {
        (n, decimal_new_from_text(b"2.0")?)
    } else {
        (-n, decimal_new_from_text(b"0.5")?)
    };
    loop {
        if n & 1 != 0 {
            decimal_mul(&mut pa, &px);
            if pa.oom {
                return None;
            }
        }
        n >>= 1;
        if n == 0 {
            break;
        }
        let x = px.clone();
        decimal_mul(&mut px, &x);
    }
    Some(pa)
}

/// `decimalFromDouble()`: `None` for a NaN or an infinity.
fn decimal_from_double(r: f64) -> Option<Decimal> {
    let (is_neg, r) = if r < 0.0 { (true, -r) } else { (false, r) };
    let a = r.to_bits() as i64;
    let (m, e) = if a == 0 || a == i64::MIN {
        (0i64, 0i64)
    } else {
        let mut e = a >> 52;
        let mut m = a & ((1i64 << 52) - 1);
        if e == 0 {
            m <<= 1;
        } else {
            m |= 1i64 << 52;
        }
        while e < 1075 && m > 0 && (m & 1) == 0 {
            m >>= 1;
            e += 1;
        }
        if is_neg {
            m = -m;
        }
        let e = e - 1075;
        if e > 971 {
            return None;
        }
        (m, e)
    };
    let mut pa = decimal_new_from_text(m.to_string().as_bytes())?;
    // (decimalMul() leaves A unchanged when the power of 2 could not be made)
    if let Some(px) = decimal_pow2(e as i32) {
        decimal_mul(&mut pa, &px);
    }
    Some(pa)
}

/// `decimalCollFunc()`: the `decimal` collation.
pub fn decimal_collation(left: &str, right: &str) -> Ordering {
    match (decimal_new_from_text(left.as_bytes()), decimal_new_from_text(right.as_bytes())) {
        (Some(mut a), Some(mut b)) => decimal_cmp(&mut a, &mut b).cmp(&0),
        _ => Ordering::Equal,
    }
}

fn some(d: &mut NewDecimal) -> Option<&mut Decimal> {
    match d {
        NewDecimal::Some(p) => Some(p),
        NewDecimal::None => None,
    }
}

/// `decimal_sum` accumulator (`sqlite3_aggregate_context`).
#[derive(Default)]
struct DecimalSum {
    p: Option<Decimal>,
}

impl DecimalSum {
    fn ctx(&mut self) -> &mut Decimal {
        self.p.get_or_insert_with(Decimal::default)
    }
}

impl WindowAggregateInstance for DecimalSum {
    fn step(&mut self, args: &[RuntimeValue]) -> Result<()> {
        let p = self.ctx();
        if !p.is_init {
            p.is_init = true;
            p.a = vec![0];
            p.n_frac = 0;
        }
        if args[0].value.is_null() {
            return Ok(());
        }
        let mut arg = decimal_new(&args[0], true)?;
        decimal_add(Some(p), some(&mut arg));
        Ok(())
    }

    fn inverse(&mut self, args: &[RuntimeValue]) -> Result<()> {
        let p = self.ctx();
        if args[0].value.is_null() {
            return Ok(());
        }
        let mut arg = decimal_new(&args[0], true)?;
        if let Some(a) = some(&mut arg) {
            a.sign = !a.sign;
        }
        decimal_add(Some(p), some(&mut arg));
        Ok(())
    }

    fn value(&self) -> Result<RuntimeValue> {
        match &self.p {
            None => Ok(RuntimeValue::null()),
            Some(p) => decimal_result(Some(&mut p.clone())),
        }
    }

    fn finalize(&mut self) -> Result<RuntimeValue> {
        match self.p.as_mut() {
            None => Ok(RuntimeValue::null()),
            Some(p) => decimal_result(Some(p)),
        }
    }
}

/// `decimalSafeInt(context, pVal, pResult)` (trunk 848cad0): the value as a 32-bit signed
/// integer, or the error C's function returns when it is out of range.
fn decimal_safe_int(v: &RuntimeValue) -> Result<i32> {
    let ii = v.value.to_integer_lossy();
    if !(-2_147_483_648..=2_147_483_647).contains(&ii) {
        return Err(SqliteError::new(
            ErrorCode::Error,
            format!("value {ii} is too large: range limit -2147483648..+2147483647"),
        ));
    }
    Ok(ii as i32)
}

/// `sqlite3_decimal_init()`
pub fn register_decimal(conn: &Connection) -> Result<()> {
    let flags = FunctionFlags::INNOCUOUS | FunctionFlags::DETERMINISTIC;
    for (name, n_arg, sci) in [("decimal", 1, false), ("decimal", 2, false), ("decimal_exp", 1, true), ("decimal_exp", 2, true)] {
        conn.create_scalar_function(name, n_arg, flags, move |args| {
            // decimalFunc()
            let mut p = decimal_new(&args[0], false)?;
            let n = if args.len() == 2 {
                let n = decimal_safe_int(&args[1])?;
                if n > 0
                    && let Some(p) = some(&mut p)
                {
                    decimal_round(p, n);
                }
                n
            } else {
                0
            };
            match some(&mut p) {
                None => Ok(RuntimeValue::null()),
                Some(p) if sci => decimal_result_sci(Some(p), n),
                Some(p) => decimal_result(Some(p)),
            }
        })?;
    }
    conn.create_scalar_function("decimal_cmp", 2, flags, |args| {
        let mut pa = decimal_new(&args[0], true)?;
        let Some(a) = some(&mut pa).filter(|a| !a.is_null) else { return Ok(RuntimeValue::null()) };
        let mut pb = decimal_new(&args[1], true)?;
        let Some(b) = some(&mut pb).filter(|b| !b.is_null) else { return Ok(RuntimeValue::null()) };
        let rc = decimal_cmp(a, b).signum();
        Ok(RuntimeValue::plain(Value::Integer(i64::from(rc))))
    })?;
    conn.create_scalar_function("decimal_add", 2, flags, |args| {
        let mut pa = decimal_new(&args[0], true)?;
        let mut pb = decimal_new(&args[1], true)?;
        // (trunk 4e512bf) "if( pA && pB ){ ... }": a NULL argument gives NULL
        if some(&mut pa).is_none() || some(&mut pb).is_none() {
            return Ok(RuntimeValue::null());
        }
        decimal_add(some(&mut pa), some(&mut pb));
        decimal_result(some(&mut pa))
    })?;
    conn.create_scalar_function("decimal_sub", 2, flags, |args| {
        let mut pa = decimal_new(&args[0], true)?;
        let mut pb = decimal_new(&args[1], true)?;
        // (trunk 4e512bf) "if( pA && pB ){ ... }"
        if some(&mut pa).is_none() {
            return Ok(RuntimeValue::null());
        }
        match some(&mut pb) {
            Some(b) => {
                b.sign = !b.sign;
                decimal_add(some(&mut pa), some(&mut pb));
                decimal_result(some(&mut pa))
            }
            None => Ok(RuntimeValue::null()),
        }
    })?;
    conn.create_scalar_function("decimal_mul", 2, flags, |args| {
        let mut pa = decimal_new(&args[0], true)?;
        let mut pb = decimal_new(&args[1], true)?;
        let (Some(a), Some(b)) = (some(&mut pa), some(&mut pb)) else { return Ok(RuntimeValue::null()) };
        if a.oom || a.is_null || b.oom || b.is_null {
            return Ok(RuntimeValue::null());
        }
        decimal_mul(a, b);
        if a.oom {
            return Ok(RuntimeValue::null());
        }
        decimal_result(Some(a))
    })?;
    conn.create_scalar_function("decimal_pow2", 1, flags, |args| {
        if let Value::Integer(_) = args[0].value {
            // (trunk 848cad0) decimalSafeInt(); "if( pA ){ decimal_result_sci(...) }"
            let n = decimal_safe_int(&args[0])?;
            return match decimal_pow2(n) {
                Some(pa) => decimal_result_sci(Some(&pa), 0),
                None => Ok(RuntimeValue::null()),
            };
        }
        Ok(RuntimeValue::null())
    })?;
    conn.create_window_function("decimal_sum", 1, flags, || Box::new(DecimalSum::default()))?;
    conn.register_collation("decimal", decimal_collation)?;
    Ok(())
}
