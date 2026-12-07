//! TCL `expr` expression parser and evaluator.

use crate::interp::{TclInterp, TclResult};
use crate::list::{parse_backslash_escape, parse_list};

#[derive(Debug, Clone)]
pub enum ExprVal {
    Int(i128),
    Float(f64),
    Str(String),
}

impl ExprVal {
    pub fn as_bool(&self) -> Result<bool, String> {
        match self {
            Self::Int(i) => Ok(*i != 0),
            Self::Float(f) => Ok(*f != 0.0),
            Self::Str(s) => parse_tcl_bool(s),
        }
    }

    pub fn as_int(&self) -> Result<i128, String> {
        match self {
            Self::Int(i) => Ok(*i),
            Self::Float(f) => Ok(*f as i128),
            Self::Str(s) => parse_tcl_int128(s.trim())
                .ok_or_else(|| format!("expected integer but got \"{s}\"")),
        }
    }

    pub fn as_float(&self) -> Result<f64, String> {
        match self {
            Self::Int(i) => Ok(*i as f64),
            Self::Float(f) => Ok(*f),
            Self::Str(s) => parse_tcl_float(s.trim())
                .ok_or_else(|| format!("expected floating-point number but got \"{s}\"")),
        }
    }

    pub fn to_tcl_string(&self) -> String {
        match self {
            Self::Int(i) => i.to_string(),
            Self::Float(f) => tcl_print_double(*f),
            Self::Str(s) => s.clone(),
        }
    }

    fn coerce_numeric(&self) -> Option<ExprVal> {
        match self {
            Self::Int(_) | Self::Float(_) => Some(self.clone()),
            Self::Str(s) => {
                let t = s.trim();
                if let Some(i) = parse_tcl_int128(t) {
                    Some(ExprVal::Int(i))
                } else if let Some(f) = parse_tcl_float(t) {
                    Some(ExprVal::Float(f))
                } else if let Ok(b) = parse_tcl_bool_word(t) {
                    Some(ExprVal::Int(i128::from(b)))
                } else {
                    None
                }
            }
        }
    }
}

pub fn parse_tcl_bool(s: &str) -> Result<bool, String> {
    let t = s.trim();
    if let Some(i) = parse_tcl_int128(t) {
        return Ok(i != 0);
    }
    if let Some(f) = parse_tcl_float(t) {
        return Ok(f != 0.0);
    }
    parse_tcl_bool_word(t)
}

fn parse_tcl_bool_word(t: &str) -> Result<bool, String> {
    if t.eq_ignore_ascii_case("true")
        || t.eq_ignore_ascii_case("yes")
        || t.eq_ignore_ascii_case("on")
    {
        Ok(true)
    } else if t.eq_ignore_ascii_case("false")
        || t.eq_ignore_ascii_case("no")
        || t.eq_ignore_ascii_case("off")
    {
        Ok(false)
    } else {
        Err(format!("expected boolean value but got \"{t}\""))
    }
}

pub fn parse_tcl_int(t: &str) -> Option<i64> {
    if t.is_empty() {
        return None;
    }
    let (neg, rest) = if let Some(r) = t.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = t.strip_prefix('+') {
        (false, r)
    } else {
        (false, t)
    };
    if rest.is_empty() {
        return None;
    }
    let abs_u: u64 = if let Some(hex) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X"))
    {
        u64::from_str_radix(hex, 16).ok()?
    } else if let Some(oct) = rest.strip_prefix("0o").or_else(|| rest.strip_prefix("0O")) {
        u64::from_str_radix(oct, 8).ok()?
    } else if let Some(bin) = rest.strip_prefix("0b").or_else(|| rest.strip_prefix("0B")) {
        u64::from_str_radix(bin, 2).ok()?
    } else if rest.len() > 1
        && rest.starts_with('0')
        && rest.bytes().all(|b| (b'0'..=b'7').contains(&b))
    {
        u64::from_str_radix(rest, 8).ok()?
    } else if rest.bytes().all(|b| b.is_ascii_digit()) {
        rest.parse::<u64>().ok()?
    } else {
        return None;
    };

    if neg {
        if abs_u == (1u64 << 63) {
            Some(i64::MIN)
        } else if abs_u < (1u64 << 63) {
            Some(-(abs_u as i64))
        } else {
            None
        }
    } else {
        Some(abs_u as i64)
    }
}

pub fn parse_tcl_int128(t: &str) -> Option<i128> {
    if t.is_empty() {
        return None;
    }
    let (neg, rest) = if let Some(r) = t.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = t.strip_prefix('+') {
        (false, r)
    } else {
        (false, t)
    };
    if rest.is_empty() {
        return None;
    }
    let abs_u: u128 = if let Some(hex) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X"))
    {
        u128::from_str_radix(hex, 16).ok()?
    } else if let Some(oct) = rest.strip_prefix("0o").or_else(|| rest.strip_prefix("0O")) {
        u128::from_str_radix(oct, 8).ok()?
    } else if let Some(bin) = rest.strip_prefix("0b").or_else(|| rest.strip_prefix("0B")) {
        u128::from_str_radix(bin, 2).ok()?
    } else if rest.len() > 1
        && rest.starts_with('0')
        && rest.bytes().all(|b| (b'0'..=b'7').contains(&b))
    {
        u128::from_str_radix(rest, 8).ok()?
    } else if rest.bytes().all(|b| b.is_ascii_digit()) {
        rest.parse::<u128>().ok()?
    } else {
        return None;
    };

    if neg {
        if abs_u == (1u128 << 127) {
            Some(i128::MIN)
        } else if abs_u < (1u128 << 127) {
            Some(-(abs_u as i128))
        } else {
            None
        }
    } else {
        Some(abs_u as i128)
    }
}

pub fn parse_tcl_float(t: &str) -> Option<f64> {
    if t.is_empty() {
        return None;
    }
    if t.eq_ignore_ascii_case("inf")
        || t.eq_ignore_ascii_case("+inf")
        || t.eq_ignore_ascii_case("infinity")
    {
        return Some(f64::INFINITY);
    }
    if t.eq_ignore_ascii_case("-inf") || t.eq_ignore_ascii_case("-infinity") {
        return Some(f64::NEG_INFINITY);
    }
    if t.eq_ignore_ascii_case("nan") || t.eq_ignore_ascii_case("-nan") {
        return Some(f64::NAN);
    }
    t.parse::<f64>().ok()
}

pub fn eval_expr(interp: &mut TclInterp, src: &str) -> TclResult<ExprVal> {
    let mut p = ExprParser {
        interp,
        src,
        bytes: src.as_bytes(),
        pos: 0,
    };
    let val = p.parse_ternary(true)?;
    p.skip_ws();
    if p.pos < p.bytes.len() {
        return Err(crate::interp::TclControl::Error(format!(
            "syntax error in expression \"{src}\" near \"{}\"",
            &src[p.pos..]
        )));
    }
    Ok(val)
}

struct ExprParser<'a, 'scope> {
    interp: &'a mut TclInterp<'scope>,
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> ExprParser<'a, '_> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b.is_ascii_whitespace() {
                self.pos += 1;
            } else if b == b'\\'
                && self.pos + 1 < self.bytes.len()
                && self.bytes[self.pos + 1] == b'\n'
            {
                self.pos += 2;
            } else {
                break;
            }
        }
    }

    fn err(&self, msg: impl Into<String>) -> crate::interp::TclControl {
        crate::interp::TclControl::Error(msg.into())
    }

    fn parse_ternary(&mut self, eval: bool) -> TclResult<ExprVal> {
        let cond = self.parse_or(eval)?;
        self.skip_ws();
        if self.pos < self.bytes.len() && self.bytes[self.pos] == b'?' {
            self.pos += 1;
            let b = if eval {
                cond.as_bool().map_err(|e| self.err(e))?
            } else {
                false
            };
            let then_v = self.parse_ternary(eval && b)?;
            self.skip_ws();
            if self.pos >= self.bytes.len() || self.bytes[self.pos] != b':' {
                return Err(self.err("missing ':' in ternary expression"));
            }
            self.pos += 1;
            let else_v = self.parse_ternary(eval && !b)?;
            Ok(if b { then_v } else { else_v })
        } else {
            Ok(cond)
        }
    }

    fn parse_or(&mut self, eval: bool) -> TclResult<ExprVal> {
        let mut left = self.parse_and(eval)?;
        loop {
            self.skip_ws();
            if self.pos + 1 < self.bytes.len()
                && self.bytes[self.pos] == b'|'
                && self.bytes[self.pos + 1] == b'|'
            {
                self.pos += 2;
                let lb = if eval {
                    left.as_bool().map_err(|e| self.err(e))?
                } else {
                    false
                };
                let right = self.parse_and(eval && !lb)?;
                if eval {
                    let rb = if lb {
                        true
                    } else {
                        right.as_bool().map_err(|e| self.err(e))?
                    };
                    left = ExprVal::Int(i128::from(lb || rb));
                }
            } else {
                break;
            }
        }
        Ok(left)
    }

    fn parse_and(&mut self, eval: bool) -> TclResult<ExprVal> {
        let mut left = self.parse_bitor(eval)?;
        loop {
            self.skip_ws();
            if self.pos + 1 < self.bytes.len()
                && self.bytes[self.pos] == b'&'
                && self.bytes[self.pos + 1] == b'&'
            {
                self.pos += 2;
                let lb = if eval {
                    left.as_bool().map_err(|e| self.err(e))?
                } else {
                    false
                };
                let right = self.parse_bitor(eval && lb)?;
                if eval {
                    let rb = if lb {
                        right.as_bool().map_err(|e| self.err(e))?
                    } else {
                        false
                    };
                    left = ExprVal::Int(i128::from(lb && rb));
                }
            } else {
                break;
            }
        }
        Ok(left)
    }

    fn parse_bitor(&mut self, eval: bool) -> TclResult<ExprVal> {
        let mut left = self.parse_bitxor(eval)?;
        loop {
            self.skip_ws();
            if self.pos < self.bytes.len()
                && self.bytes[self.pos] == b'|'
                && (self.pos + 1 >= self.bytes.len() || self.bytes[self.pos + 1] != b'|')
            {
                self.pos += 1;
                let right = self.parse_bitxor(eval)?;
                if eval {
                    let a = left.as_int().map_err(|e| self.err(e))?;
                    let b = right.as_int().map_err(|e| self.err(e))?;
                    left = ExprVal::Int(a | b);
                }
            } else {
                break;
            }
        }
        Ok(left)
    }

    fn parse_bitxor(&mut self, eval: bool) -> TclResult<ExprVal> {
        let mut left = self.parse_bitand(eval)?;
        loop {
            self.skip_ws();
            if self.pos < self.bytes.len() && self.bytes[self.pos] == b'^' {
                self.pos += 1;
                let right = self.parse_bitand(eval)?;
                if eval {
                    let a = left.as_int().map_err(|e| self.err(e))?;
                    let b = right.as_int().map_err(|e| self.err(e))?;
                    left = ExprVal::Int(a ^ b);
                }
            } else {
                break;
            }
        }
        Ok(left)
    }

    fn parse_bitand(&mut self, eval: bool) -> TclResult<ExprVal> {
        let mut left = self.parse_eq(eval)?;
        loop {
            self.skip_ws();
            if self.pos < self.bytes.len()
                && self.bytes[self.pos] == b'&'
                && (self.pos + 1 >= self.bytes.len() || self.bytes[self.pos + 1] != b'&')
            {
                self.pos += 1;
                let right = self.parse_eq(eval)?;
                if eval {
                    let a = left.as_int().map_err(|e| self.err(e))?;
                    let b = right.as_int().map_err(|e| self.err(e))?;
                    left = ExprVal::Int(a & b);
                }
            } else {
                break;
            }
        }
        Ok(left)
    }

    fn parse_eq(&mut self, eval: bool) -> TclResult<ExprVal> {
        let mut left = self.parse_rel(eval)?;
        loop {
            self.skip_ws();
            let op = if self.starts_with_bytes(b"==") {
                self.pos += 2;
                Some("==")
            } else if self.starts_with_bytes(b"!=") {
                self.pos += 2;
                Some("!=")
            } else if self.starts_with_kw("eq") {
                self.pos += 2;
                Some("eq")
            } else if self.starts_with_kw("ne") {
                self.pos += 2;
                Some("ne")
            } else if self.starts_with_kw("in") {
                self.pos += 2;
                Some("in")
            } else if self.starts_with_kw("ni") {
                self.pos += 2;
                Some("ni")
            } else {
                None
            };
            let Some(op) = op else { break };
            let right = self.parse_rel(eval)?;
            if eval {
                let res = match op {
                    "eq" => left.to_tcl_string() == right.to_tcl_string(),
                    "ne" => left.to_tcl_string() != right.to_tcl_string(),
                    "in" | "ni" => {
                        let needle = left.to_tcl_string();
                        let haystack =
                            parse_list(&right.to_tcl_string()).map_err(|e| self.err(e))?;
                        let found = haystack.iter().any(|x| x == &needle);
                        if op == "in" { found } else { !found }
                    }
                    "==" => cmp_tcl_vals(&left, &right) == Some(std::cmp::Ordering::Equal),
                    "!=" => cmp_tcl_vals(&left, &right) != Some(std::cmp::Ordering::Equal),
                    _ => unreachable!(),
                };
                left = ExprVal::Int(i128::from(res));
            }
        }
        Ok(left)
    }

    fn parse_rel(&mut self, eval: bool) -> TclResult<ExprVal> {
        let mut left = self.parse_shift(eval)?;
        loop {
            self.skip_ws();
            let op = if self.starts_with_bytes(b"<=") {
                self.pos += 2;
                Some("<=")
            } else if self.starts_with_bytes(b">=") {
                self.pos += 2;
                Some(">=")
            } else if self.starts_with_bytes(b"<") && !self.starts_with_bytes(b"<<") {
                self.pos += 1;
                Some("<")
            } else if self.starts_with_bytes(b">") && !self.starts_with_bytes(b">>") {
                self.pos += 1;
                Some(">")
            } else {
                None
            };
            let Some(op) = op else { break };
            let right = self.parse_shift(eval)?;
            if eval {
                let ord = cmp_tcl_vals(&left, &right);
                let res = matches!(
                    (op, ord),
                    ("<", Some(std::cmp::Ordering::Less))
                        | (
                            "<=",
                            Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
                        )
                        | (">", Some(std::cmp::Ordering::Greater))
                        | (
                            ">=",
                            Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal)
                        )
                );
                left = ExprVal::Int(i128::from(res));
            }
        }
        Ok(left)
    }

    fn parse_shift(&mut self, eval: bool) -> TclResult<ExprVal> {
        let mut left = self.parse_add(eval)?;
        loop {
            self.skip_ws();
            let op = if self.starts_with_bytes(b"<<") {
                self.pos += 2;
                Some("<<")
            } else if self.starts_with_bytes(b">>") {
                self.pos += 2;
                Some(">>")
            } else {
                None
            };
            let Some(op) = op else { break };
            let right = self.parse_add(eval)?;
            if eval {
                let a = left.as_int().map_err(|e| self.err(e))?;
                let b = right.as_int().map_err(|e| self.err(e))?;
                let sh = (b & 127) as u32;
                left = ExprVal::Int(if op == "<<" {
                    a.wrapping_shl(sh)
                } else {
                    a.wrapping_shr(sh)
                });
            }
        }
        Ok(left)
    }

    fn parse_add(&mut self, eval: bool) -> TclResult<ExprVal> {
        let mut left = self.parse_mul(eval)?;
        loop {
            self.skip_ws();
            if self.pos < self.bytes.len()
                && (self.bytes[self.pos] == b'+' || self.bytes[self.pos] == b'-')
            {
                let op = self.bytes[self.pos];
                self.pos += 1;
                let right = self.parse_mul(eval)?;
                if eval {
                    left = arith_binop(&left, &right, op).map_err(|e| self.err(e))?;
                }
            } else {
                break;
            }
        }
        Ok(left)
    }

    fn parse_mul(&mut self, eval: bool) -> TclResult<ExprVal> {
        let mut left = self.parse_pow(eval)?;
        loop {
            self.skip_ws();
            if self.pos < self.bytes.len() {
                let b = self.bytes[self.pos];
                if b == b'*' && !self.starts_with_bytes(b"**") {
                    self.pos += 1;
                    let right = self.parse_pow(eval)?;
                    if eval {
                        left = arith_binop(&left, &right, b'*').map_err(|e| self.err(e))?;
                    }
                } else if b == b'/' || b == b'%' {
                    self.pos += 1;
                    let right = self.parse_pow(eval)?;
                    if eval {
                        left = arith_binop(&left, &right, b).map_err(|e| self.err(e))?;
                    }
                } else {
                    break;
                }
            } else {
                break;
            }
        }
        Ok(left)
    }

    fn parse_pow(&mut self, eval: bool) -> TclResult<ExprVal> {
        let base = self.parse_unary(eval)?;
        self.skip_ws();
        if self.starts_with_bytes(b"**") {
            self.pos += 2;
            let exp = self.parse_pow(eval)?;
            if eval {
                let b_num = base
                    .coerce_numeric()
                    .ok_or_else(|| self.err("non-numeric operand to **"))?;
                let e_num = exp
                    .coerce_numeric()
                    .ok_or_else(|| self.err("non-numeric operand to **"))?;
                match (b_num, e_num) {
                    (ExprVal::Int(bi), ExprVal::Int(ei)) if (0..=62).contains(&ei) => {
                        Ok(ExprVal::Int(bi.wrapping_pow(ei as u32)))
                    }
                    (bv, ev) => Ok(ExprVal::Float(
                        bv.as_float().unwrap().powf(ev.as_float().unwrap()),
                    )),
                }
            } else {
                Ok(ExprVal::Int(0))
            }
        } else {
            Ok(base)
        }
    }

    fn parse_unary(&mut self, eval: bool) -> TclResult<ExprVal> {
        self.skip_ws();
        if self.pos >= self.bytes.len() {
            return Err(self.err("unexpected end of expression"));
        }
        match self.bytes[self.pos] {
            b'-' => {
                self.pos += 1;
                let v = self.parse_unary(eval)?;
                if !eval {
                    return Ok(ExprVal::Int(0));
                }
                match v.coerce_numeric().ok_or_else(|| {
                    self.err("can't use non-numeric string as operand of \"-\"".to_string())
                })? {
                    ExprVal::Int(i) => Ok(ExprVal::Int(i.wrapping_neg())),
                    ExprVal::Float(f) => Ok(ExprVal::Float(-f)),
                    ExprVal::Str(_) => unreachable!(),
                }
            }
            b'+' => {
                self.pos += 1;
                let v = self.parse_unary(eval)?;
                if !eval {
                    return Ok(ExprVal::Int(0));
                }
                v.coerce_numeric()
                    .ok_or_else(|| self.err("can't use non-numeric string as operand of \"+\""))
            }
            b'!' => {
                self.pos += 1;
                let v = self.parse_unary(eval)?;
                if !eval {
                    return Ok(ExprVal::Int(0));
                }
                let b = v.as_bool().map_err(|e| self.err(e))?;
                Ok(ExprVal::Int(i128::from(!b)))
            }
            b'~' => {
                self.pos += 1;
                let v = self.parse_unary(eval)?;
                if !eval {
                    return Ok(ExprVal::Int(0));
                }
                let i = v.as_int().map_err(|e| self.err(e))?;
                Ok(ExprVal::Int(!i))
            }
            _ => self.parse_primary(eval),
        }
    }

    fn parse_primary(&mut self, eval: bool) -> TclResult<ExprVal> {
        self.skip_ws();
        if self.pos >= self.bytes.len() {
            return Err(self.err("unexpected end of expression"));
        }
        match self.bytes[self.pos] {
            b'(' => {
                self.pos += 1;
                let v = self.parse_ternary(eval)?;
                self.skip_ws();
                if self.pos >= self.bytes.len() || self.bytes[self.pos] != b')' {
                    return Err(self.err("unmatched '(' in expression"));
                }
                self.pos += 1;
                Ok(v)
            }
            b'{' => {
                self.pos += 1;
                let start = self.pos;
                let mut depth = 1usize;
                while self.pos < self.bytes.len() && depth > 0 {
                    if self.bytes[self.pos] == b'\\' && self.pos + 1 < self.bytes.len() {
                        self.pos += 2;
                        continue;
                    }
                    if self.bytes[self.pos] == b'{' {
                        depth += 1;
                    } else if self.bytes[self.pos] == b'}' {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    self.pos += 1;
                }
                if depth != 0 {
                    return Err(self.err("unclosed '{' in expression"));
                }
                let s = self.src[start..self.pos].to_string();
                self.pos += 1;
                Ok(ExprVal::Str(s))
            }
            b'"' => {
                self.pos += 1;
                let mut out = String::new();
                while self.pos < self.bytes.len() && self.bytes[self.pos] != b'"' {
                    match self.bytes[self.pos] {
                        b'\\' => {
                            let (esc, nxt) = parse_backslash_escape(self.src, self.pos);
                            out.push_str(&esc);
                            self.pos = nxt;
                        }
                        b'$' => {
                            let (val, nxt) = self.interp.subst_dollar(self.src, self.pos, eval)?;
                            out.push_str(&val);
                            self.pos = nxt;
                        }
                        b'[' => {
                            let (val, nxt) = self.interp.subst_bracket(self.src, self.pos, eval)?;
                            out.push_str(&val);
                            self.pos = nxt;
                        }
                        _ => {
                            let ch = self.src[self.pos..].chars().next().unwrap();
                            out.push(ch);
                            self.pos += ch.len_utf8();
                        }
                    }
                }
                if self.pos >= self.bytes.len() {
                    return Err(self.err("unclosed '\"' in expression"));
                }
                self.pos += 1;
                // (a quoted numeric constant is a shared literal object that the expression then
                // uses as a number)
                if let Some(n) = ExprVal::Str(out.clone()).coerce_numeric() {
                    let rep = match n {
                        ExprVal::Int(_) => crate::interp::Rep::Int,
                        _ => crate::interp::Rep::Double,
                    };
                    if eval {
                        self.interp.lit_reps.insert(out.clone(), rep);
                    }
                }
                Ok(ExprVal::Str(out))
            }
            b'$' => {
                let (val, nxt) = self.interp.subst_dollar(self.src, self.pos, eval)?;
                self.pos = nxt;
                let v = str_to_expr_val(val);
                self.interp.shimmer_last_var(match v.coerce_numeric() {
                    Some(ExprVal::Int(_)) => crate::interp::Rep::Int,
                    Some(ExprVal::Float(_)) => crate::interp::Rep::Double,
                    _ => crate::interp::Rep::Str,
                });
                Ok(v)
            }
            b'[' => {
                let (val, nxt) = self.interp.subst_bracket(self.src, self.pos, eval)?;
                self.pos = nxt;
                Ok(str_to_expr_val(val))
            }
            b'0'..=b'9' | b'.' => {
                let start = self.pos;
                if self.bytes[self.pos] == b'0'
                    && self.pos + 1 < self.bytes.len()
                    && matches!(
                        self.bytes[self.pos + 1],
                        b'x' | b'X' | b'o' | b'O' | b'b' | b'B'
                    )
                {
                    self.pos += 2;
                    while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_hexdigit() {
                        self.pos += 1;
                    }
                    let tok = &self.src[start..self.pos];
                    let iv = parse_tcl_int128(tok)
                        .ok_or_else(|| self.err(format!("invalid integer \"{tok}\"")))?;
                    // (a numeric constant of an expression is a literal object with that
                    // representation, shared with every script literal of the same text)
                    self.interp.lit_reps.insert(tok.to_owned(), crate::interp::Rep::Int);
                    return Ok(ExprVal::Int(iv));
                }

                let mut is_float = false;
                while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                    self.pos += 1;
                }
                if self.pos < self.bytes.len() && self.bytes[self.pos] == b'.' {
                    is_float = true;
                    self.pos += 1;
                    while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                        self.pos += 1;
                    }
                }
                if self.pos < self.bytes.len()
                    && (self.bytes[self.pos] == b'e' || self.bytes[self.pos] == b'E')
                {
                    is_float = true;
                    self.pos += 1;
                    if self.pos < self.bytes.len()
                        && (self.bytes[self.pos] == b'+' || self.bytes[self.pos] == b'-')
                    {
                        self.pos += 1;
                    }
                    while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                        self.pos += 1;
                    }
                }
                let tok = &self.src[start..self.pos];
                if is_float {
                    let fv = parse_tcl_float(tok)
                        .ok_or_else(|| self.err(format!("invalid float \"{tok}\"")))?;
                    self.interp.lit_reps.insert(tok.to_owned(), crate::interp::Rep::Double);
                    Ok(ExprVal::Float(fv))
                } else if let Some(iv) = parse_tcl_int128(tok) {
                    self.interp.lit_reps.insert(tok.to_owned(), crate::interp::Rep::Int);
                    Ok(ExprVal::Int(iv))
                } else if let Some(fv) = parse_tcl_float(tok) {
                    self.interp.lit_reps.insert(tok.to_owned(), crate::interp::Rep::Double);
                    Ok(ExprVal::Float(fv))
                } else {
                    Err(self.err(format!("invalid number \"{tok}\"")))
                }
            }
            _ if is_ident_start(self.bytes[self.pos]) => {
                let start = self.pos;
                while self.pos < self.bytes.len() && is_ident_cont(self.bytes[self.pos]) {
                    self.pos += 1;
                }
                let ident = &self.src[start..self.pos];
                self.skip_ws();
                if self.pos < self.bytes.len() && self.bytes[self.pos] == b'(' {
                    self.pos += 1;
                    let mut args = Vec::new();
                    self.skip_ws();
                    if self.pos < self.bytes.len() && self.bytes[self.pos] != b')' {
                        loop {
                            args.push(self.parse_ternary(eval)?);
                            self.skip_ws();
                            if self.pos < self.bytes.len() && self.bytes[self.pos] == b',' {
                                self.pos += 1;
                            } else {
                                break;
                            }
                        }
                    }
                    if self.pos >= self.bytes.len() || self.bytes[self.pos] != b')' {
                        return Err(self.err(format!("missing ')' after {ident}(")));
                    }
                    self.pos += 1;
                    if !eval {
                        return Ok(ExprVal::Int(0));
                    }
                    eval_math_func(ident, &args).map_err(|e| self.err(e))
                } else if let Ok(b) = parse_tcl_bool_word(ident) {
                    Ok(ExprVal::Int(i128::from(b)))
                } else if let Some(fv) = parse_tcl_float(ident) {
                    Ok(ExprVal::Float(fv))
                } else {
                    Err(self.err(format!("invalid bareword \"{ident}\" in expression")))
                }
            }
            other => Err(self.err(format!(
                "unexpected character '{}' in expression \"{}\"",
                other as char, self.src
            ))),
        }
    }

    fn starts_with_bytes(&self, pat: &[u8]) -> bool {
        self.bytes[self.pos..].starts_with(pat)
    }

    fn starts_with_kw(&self, kw: &str) -> bool {
        let kb = kw.as_bytes();
        if !self.bytes[self.pos..].starts_with(kb) {
            return false;
        }
        let after = self.pos + kb.len();
        after >= self.bytes.len() || !is_ident_cont(self.bytes[after])
    }
}

fn str_to_expr_val(s: String) -> ExprVal {
    let t = s.trim();
    if let Some(i) = parse_tcl_int128(t)
        && t == i.to_string()
    {
        return ExprVal::Int(i);
    }
    ExprVal::Str(s)
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn cmp_tcl_vals(a: &ExprVal, b: &ExprVal) -> Option<std::cmp::Ordering> {
    if let (Some(na), Some(nb)) = (a.coerce_numeric(), b.coerce_numeric()) {
        match (na, nb) {
            (ExprVal::Int(ia), ExprVal::Int(ib)) => Some(ia.cmp(&ib)),
            (va, vb) => va.as_float().ok()?.partial_cmp(&vb.as_float().ok()?),
        }
    } else {
        Some(a.to_tcl_string().cmp(&b.to_tcl_string()))
    }
}

fn arith_binop(a: &ExprVal, b: &ExprVal, op: u8) -> Result<ExprVal, String> {
    let na = a.coerce_numeric().ok_or_else(|| {
        format!(
            "can't use non-numeric string \"{}\" as operand",
            a.to_tcl_string()
        )
    })?;
    let nb = b.coerce_numeric().ok_or_else(|| {
        format!(
            "can't use non-numeric string \"{}\" as operand",
            b.to_tcl_string()
        )
    })?;

    match (na, nb) {
        (ExprVal::Int(ia), ExprVal::Int(ib)) => match op {
            b'+' => Ok(ExprVal::Int(ia.wrapping_add(ib))),
            b'-' => Ok(ExprVal::Int(ia.wrapping_sub(ib))),
            b'*' => Ok(ExprVal::Int(ia.wrapping_mul(ib))),
            b'/' => {
                if ib == 0 {
                    return Err("divide by zero".to_string());
                }
                // TCL integer division floors toward -infinity!
                let d = ia.wrapping_div(ib);
                let r = ia.wrapping_rem(ib);
                if r != 0 && ((r < 0) != (ib < 0)) {
                    Ok(ExprVal::Int(d - 1))
                } else {
                    Ok(ExprVal::Int(d))
                }
            }
            b'%' => {
                if ib == 0 {
                    return Err("divide by zero".to_string());
                }
                let r = ia.wrapping_rem(ib);
                if r != 0 && ((r < 0) != (ib < 0)) {
                    Ok(ExprVal::Int(r + ib))
                } else {
                    Ok(ExprVal::Int(r))
                }
            }
            _ => unreachable!(),
        },
        (va, vb) => {
            let fa = va.as_float()?;
            let fb = vb.as_float()?;
            match op {
                b'+' => Ok(ExprVal::Float(fa + fb)),
                b'-' => Ok(ExprVal::Float(fa - fb)),
                b'*' => Ok(ExprVal::Float(fa * fb)),
                b'/' => {
                    if fb == 0.0 {
                        return Err("divide by zero".to_string());
                    }
                    Ok(ExprVal::Float(fa / fb))
                }
                b'%' => Err("can't use floating-point value as operand of \"%\"".to_string()),
                _ => unreachable!(),
            }
        }
    }
}

/// The argument of `int()` / `wide()`: a number (a string such as "2.0" is read as one) is
/// truncated toward zero, as Tcl's ExprIntFunc does.
fn math_int_arg(arg: &ExprVal) -> Result<i128, String> {
    match arg {
        ExprVal::Str(s) if parse_tcl_int128(s.trim()).is_none() => match parse_tcl_float(s.trim()) {
            Some(f) if f.is_finite() => Ok(f.trunc() as i128),
            _ => arg.as_int(),
        },
        ExprVal::Float(f) if !f.is_finite() => Err("integer value too large to represent".to_string()),
        _ => arg.as_int(),
    }
}

/// `::tcl::mathfunc::NAME arg ...`: the math function as a command (Tcl defines one per
/// function); the arguments are read as numbers where they look like one.
pub fn math_func_command(name: &str, args: &[String]) -> Result<ExprVal, String> {
    let vals: Vec<ExprVal> = args
        .iter()
        .map(|a| match parse_tcl_int128(a.trim()) {
            Some(i) => ExprVal::Int(i),
            None => match parse_tcl_float(a.trim()) {
                Some(f) => ExprVal::Float(f),
                None => ExprVal::Str(a.clone()),
            },
        })
        .collect();
    eval_math_func(name, &vals)
}

fn eval_math_func(name: &str, args: &[ExprVal]) -> Result<ExprVal, String> {
    match name {
        "abs" => {
            if args.len() != 1 {
                return Err("wrong # args to mathfunc abs".to_string());
            }
            match args[0].coerce_numeric().ok_or("non-numeric arg to abs")? {
                ExprVal::Int(i) => Ok(ExprVal::Int(i.wrapping_abs())),
                ExprVal::Float(f) => Ok(ExprVal::Float(f.abs())),
                ExprVal::Str(_) => unreachable!(),
            }
        }
        "wide" => {
            if args.len() != 1 {
                return Err("wrong # args to mathfunc wide".to_string());
            }
            Ok(ExprVal::Int((math_int_arg(&args[0])? as i64) as i128))
        }
        "int" | "entier" => {
            if args.len() != 1 {
                return Err(format!("wrong # args to mathfunc {name}"));
            }
            Ok(ExprVal::Int(math_int_arg(&args[0])?))
        }
        "double" => {
            if args.len() != 1 {
                return Err("wrong # args to mathfunc double".to_string());
            }
            Ok(ExprVal::Float(args[0].as_float()?))
        }
        "round" => {
            if args.len() != 1 {
                return Err("wrong # args to mathfunc round".to_string());
            }
            Ok(ExprVal::Int(args[0].as_float()?.round() as i128))
        }
        "floor" => Ok(ExprVal::Float(
            args.first().ok_or("arg")?.as_float()?.floor(),
        )),
        "ceil" => Ok(ExprVal::Float(
            args.first().ok_or("arg")?.as_float()?.ceil(),
        )),
        "sqrt" => Ok(ExprVal::Float(
            args.first().ok_or("arg")?.as_float()?.sqrt(),
        )),
        "log" => Ok(ExprVal::Float(args.first().ok_or("arg")?.as_float()?.ln())),
        "log10" => Ok(ExprVal::Float(
            args.first().ok_or("arg")?.as_float()?.log10(),
        )),
        "exp" => Ok(ExprVal::Float(args.first().ok_or("arg")?.as_float()?.exp())),
        "sin" => Ok(ExprVal::Float(args.first().ok_or("arg")?.as_float()?.sin())),
        "cos" => Ok(ExprVal::Float(args.first().ok_or("arg")?.as_float()?.cos())),
        "pow" => {
            if args.len() != 2 {
                return Err("wrong # args to mathfunc pow".to_string());
            }
            Ok(ExprVal::Float(
                args[0].as_float()?.powf(args[1].as_float()?),
            ))
        }
        "fmod" => {
            if args.len() != 2 {
                return Err("wrong # args to mathfunc fmod".to_string());
            }
            Ok(ExprVal::Float(args[0].as_float()? % args[1].as_float()?))
        }
        "min" => {
            if args.is_empty() {
                return Err("not enough arguments for math function \"min\"".to_string());
            }
            let mut best = args[0].clone();
            for a in &args[1..] {
                if cmp_tcl_vals(a, &best) == Some(std::cmp::Ordering::Less) {
                    best = a.clone();
                }
            }
            Ok(best)
        }
        "max" => {
            if args.is_empty() {
                return Err("not enough arguments for math function \"max\"".to_string());
            }
            let mut best = args[0].clone();
            for a in &args[1..] {
                if cmp_tcl_vals(a, &best) == Some(std::cmp::Ordering::Greater) {
                    best = a.clone();
                }
            }
            Ok(best)
        }
        "isnan" => Ok(ExprVal::Int(i128::from(
            args.first().ok_or("arg")?.as_float()?.is_nan(),
        ))),
        "isinf" => Ok(ExprVal::Int(i128::from(
            args.first().ok_or("arg")?.as_float()?.is_infinite(),
        ))),
        "bool" => Ok(ExprVal::Int(i128::from(
            args.first().ok_or("arg")?.as_bool()?,
        ))),
        "srand" => {
            // Tcl's generator (tclExecute/tclBasic.c): Park-Miller, seed 0 and IM-1 are remapped, and
            // the seed is stepped once so the first rand() is the second value of the sequence.
            let mut seed = args.first().map(|v| v.as_int()).transpose()?.unwrap_or(1) as i64;
            seed = seed.rem_euclid(TCL_RAND_IM - 1);
            if seed == 0 {
                seed = 123_459_876;
            }
            RAND_STATE.store(seed, std::sync::atomic::Ordering::Relaxed);
            let _ = tcl_rand_step();
            Ok(ExprVal::Float(0.5))
        }
        "rand" => Ok(ExprVal::Float(tcl_rand_step() as f64 * (1.0 / TCL_RAND_IM as f64))),
        other => Err(format!("unknown math function \"{other}\"")),
    }
}

// (the linked `tcl_precision` variable, read by Tcl_PrintDouble)
thread_local! {
    static TCL_PRECISION: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// The value of the linked `tcl_precision` variable (0..=17).
pub fn set_tcl_precision(p: u32) {
    TCL_PRECISION.with(|c| c.set(p));
}

/// Tcl_PrintDouble (Tcl 8.6). With tcl_precision 0: the shortest digits that read back as
/// `r`; otherwise that many significant digits. E format ("d.ddde+X") is used when the
/// decimal exponent is below -4 or above 16, otherwise F format with at least one digit
/// after the point.
pub fn tcl_print_double(r: f64) -> String {
    if r.is_nan() {
        return "NaN".to_owned();
    }
    if r.is_infinite() {
        return if r < 0.0 { "-Inf".to_owned() } else { "Inf".to_owned() };
    }
    // (TclDoubleDigits: the shortest digits, or with tcl_precision set that many significant
    // digits with trailing zeros removed; the layout is the same, except that the E-format
    // exponent is "%+03d" with a precision and "%+d" without)
    let precision = TCL_PRECISION.with(std::cell::Cell::get);
    let sci = if precision == 0 {
        format!("{:e}", r.abs())
    } else {
        format!("{:.*e}", precision as usize - 1, r.abs())
    };
    let (mant, exp) = sci.split_once('e').unwrap_or((sci.as_str(), "0"));
    let exponent: i32 = exp.parse().unwrap_or(0);
    let mut digits: String = mant.chars().filter(char::is_ascii_digit).collect();
    while digits.len() > 1 && digits.ends_with('0') {
        digits.pop();
    }
    let mut out = String::new();
    if r.is_sign_negative() {
        out.push('-');
    }
    if exponent < -4 || exponent > 16 {
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        if precision == 0 {
            out.push_str(&format!("e{exponent:+}"));
        } else {
            out.push_str(&format!("e{}{:02}", if exponent < 0 { '-' } else { '+' }, exponent.abs()));
        }
    } else if exponent < 0 {
        out.push_str("0.");
        for _ in 0..(-exponent - 1) {
            out.push('0');
        }
        out.push_str(&digits);
    } else {
        let int_len = exponent as usize + 1;
        if digits.len() <= int_len {
            out.push_str(&digits);
            for _ in digits.len()..int_len {
                out.push('0');
            }
            out.push_str(".0");
        } else {
            out.push_str(&digits[..int_len]);
            out.push('.');
            out.push_str(&digits[int_len..]);
        }
    }
    out
}


/// C printf "%.*e": one digit before the point, `prec` after it, and an exponent of at least
/// two digits.
pub fn c_format_e(v: f64, prec: usize, upper: bool) -> String {
    if !v.is_finite() {
        return c_nonfinite(v, upper);
    }
    let s = format!("{v:.prec$e}");
    let (mant, exp) = s.split_once('e').unwrap_or((s.as_str(), "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let e = if upper { 'E' } else { 'e' };
    format!("{mant}{e}{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs())
}

/// C printf "%.*g": `prec` significant digits (0 counts as 1), E style when the exponent is
/// below -4 or not below `prec`, trailing zeros removed.
pub fn c_format_g(v: f64, prec: usize, upper: bool) -> String {
    if !v.is_finite() {
        return c_nonfinite(v, upper);
    }
    let p = prec.max(1);
    if v == 0.0 {
        return if v.is_sign_negative() { "-0".to_owned() } else { "0".to_owned() };
    }
    let probe = format!("{:.*e}", p - 1, v);
    let exp: i32 = probe.split_once('e').map_or(0, |(_, e)| e.parse().unwrap_or(0));
    let trim = |t: String| -> String {
        if t.contains('.') {
            t.trim_end_matches('0').trim_end_matches('.').to_owned()
        } else {
            t
        }
    };
    if exp < -4 || exp >= p as i32 {
        let e = c_format_e(v, p - 1, upper);
        let (mant, rest) = e.split_at(e.find(['e', 'E']).unwrap_or(e.len()));
        format!("{}{rest}", trim(mant.to_owned()))
    } else {
        let decimals = (p as i32 - 1 - exp).max(0) as usize;
        trim(format!("{v:.decimals$}"))
    }
}

fn c_nonfinite(v: f64, upper: bool) -> String {
    let s = if v.is_nan() { "nan" } else if v < 0.0 { "-inf" } else { "inf" };
    if upper { s.to_uppercase() } else { s.to_owned() }
}

const TCL_RAND_IM: i64 = 2_147_483_647;
static RAND_STATE: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1_234_567);

/// One step of Tcl's Park-Miller generator (IA=16807, IQ=127773, IR=2836).
fn tcl_rand_step() -> i64 {
    let s = RAND_STATE.load(std::sync::atomic::Ordering::Relaxed);
    let t = s / 127_773;
    let mut n = 16_807 * (s - t * 127_773) - 2_836 * t;
    if n < 0 {
        n += TCL_RAND_IM;
    }
    RAND_STATE.store(n, std::sync::atomic::Ordering::Relaxed);
    n
}
