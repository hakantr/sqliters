//! Port of `ext/misc/regexp.c` (SQLite 3.54.1): the NFA matcher behind `regexp(P,S)` /
//! `S REGEXP P` and the case-insensitive `regexpi(P,S)`. The SQLite shell registers it on every
//! connection (`sqlite3_regexp_init` in `open_db()`), testfixture through
//! `load_static_extension`.

use sqliters_types::{ErrorCode, Result, RuntimeValue, SqliteError, Value};

use crate::Connection;
use sqliters_types::FunctionFlags;

const RE_EOF: u32 = 0;
const RE_START: i64 = 0x0fff_ffff;

const RE_OP_MATCH: u8 = 1;
const RE_OP_ANY: u8 = 2;
const RE_OP_ANYSTAR: u8 = 3;
const RE_OP_FORK: u8 = 4;
const RE_OP_GOTO: u8 = 5;
const RE_OP_ACCEPT: u8 = 6;
const RE_OP_CC_INC: u8 = 7;
const RE_OP_CC_EXC: u8 = 8;
const RE_OP_CC_VALUE: u8 = 9;
const RE_OP_CC_RANGE: u8 = 10;
const RE_OP_WORD: u8 = 11;
const RE_OP_NOTWORD: u8 = 12;
const RE_OP_DIGIT: u8 = 13;
const RE_OP_NOTDIGIT: u8 = 14;
const RE_OP_SPACE: u8 = 15;
const RE_OP_NOTSPACE: u8 = 16;
const RE_OP_BOUNDARY: u8 = 17;
const RE_OP_ATSTART: u8 = 18;
/// Currently at the end of the string (trunk 3e5b45b)
const RE_OP_ATEND: u8 = 19;

/// `ReInput`
struct ReInput<'a> {
    z: &'a [u8],
    i: usize,
}

impl ReInput<'_> {
    fn mx(&self) -> usize {
        self.z.len()
    }
}

/// `ReCompiled`
struct ReCompiled {
    a_op: Vec<u8>,
    a_arg: Vec<i32>,
    no_case: bool,
    z_init: Vec<u8>,
    mx_alloc: usize,
    n_alloc: usize,
    err: Option<&'static str>,
    /// Current nesting depth of "(...)" (regexp.c `nDepth`, C 54728c3).
    n_depth: u32,
}

/// regexp.c `RE_MAX_DEPTH`: maximum nesting depth of "(...)" in a pattern; bounds the
/// recursion in `re_subcompile_re()` / `re_subcompile_string()`.
const RE_MAX_DEPTH: u32 = 1000;

/// `re_next_char()`: UTF-8 to code point; malformed sequences are U+FFFD.
fn re_next_char(p: &mut ReInput<'_>) -> u32 {
    if p.i >= p.mx() {
        return 0;
    }
    let z = p.z;
    let mut c = u32::from(z[p.i]);
    p.i += 1;
    if c >= 0x80 {
        let cont = |k: usize| z.get(k).is_some_and(|b| b & 0xc0 == 0x80);
        if (c & 0xe0) == 0xc0 && p.i < p.mx() && cont(p.i) {
            c = (c & 0x1f) << 6 | u32::from(z[p.i] & 0x3f);
            p.i += 1;
            if c < 0x80 {
                c = 0xfffd;
            }
        } else if (c & 0xf0) == 0xe0 && p.i + 1 < p.mx() && cont(p.i) && cont(p.i + 1) {
            c = (c & 0x0f) << 12 | (u32::from(z[p.i] & 0x3f) << 6) | u32::from(z[p.i + 1] & 0x3f);
            p.i += 2;
            if c <= 0x7ff || (0xd800..=0xdfff).contains(&c) {
                c = 0xfffd;
            }
        } else if (c & 0xf8) == 0xf0 && p.i + 2 < p.mx() && cont(p.i) && cont(p.i + 1) && cont(p.i + 2) {
            c = (c & 0x07) << 18
                | (u32::from(z[p.i] & 0x3f) << 12)
                | (u32::from(z[p.i + 1] & 0x3f) << 6)
                | u32::from(z[p.i + 2] & 0x3f);
            p.i += 3;
            if c <= 0xffff || c > 0x10ffff {
                c = 0xfffd;
            }
        } else {
            c = 0xfffd;
        }
    }
    c
}

/// `re_fold()` (`regexp.c:193`, trunk `5966891`): ASCII upper-case to lower-case.
fn re_fold(c: u32) -> u32 {
    if (u32::from(b'A')..=u32::from(b'Z')).contains(&c) {
        c + u32::from(b'a' - b'A')
    } else {
        c
    }
}

fn next_char(no_case: bool, p: &mut ReInput<'_>) -> u32 {
    let c = re_next_char(p);
    if no_case { re_fold(c) } else { c }
}

fn re_word_char(c: i64) -> bool {
    (i64::from(b'0')..=i64::from(b'9')).contains(&c)
        || (i64::from(b'a')..=i64::from(b'z')).contains(&c)
        || (i64::from(b'A')..=i64::from(b'Z')).contains(&c)
        || c == i64::from(b'_')
}

fn re_digit_char(c: i64) -> bool {
    (i64::from(b'0')..=i64::from(b'9')).contains(&c)
}

fn re_space_char(c: i64) -> bool {
    matches!(c, 0x20 | 0x09 | 0x0a | 0x0d | 0x0b | 0x0c)
}

fn add_state(set: &mut Vec<usize>, s: usize) {
    if !set.contains(&s) {
        set.push(s);
    }
}

/// `re_match()`: true on a match.
fn re_match(re: &ReCompiled, z_in: &[u8]) -> bool {
    let mut input = ReInput { z: z_in, i: 0 };
    let mut c: i64 = RE_START;
    let n_init = re.z_init.len();
    if n_init > 0 {
        let x = re.z_init[0];
        while input.i + n_init <= input.mx()
            && (z_in[input.i] != x || z_in[input.i..input.i + n_init] != re.z_init[..])
        {
            input.i += 1;
        }
        if input.i + n_init > input.mx() {
            return false;
        }
        c = RE_START - 1;
    }
    let mut p_next: Vec<usize> = vec![0];
    let mut p_this: Vec<usize> = Vec::new();
    while c != i64::from(RE_EOF) && !p_next.is_empty() {
        let c_prev = c;
        c = i64::from(next_char(re.no_case, &mut input));
        std::mem::swap(&mut p_this, &mut p_next);
        p_next.clear();
        let mut i = 0;
        while i < p_this.len() {
            let x = p_this[i];
            i += 1;
            let arg = re.a_arg[x];
            match re.a_op[x] {
                RE_OP_MATCH => {
                    if i64::from(arg) == c {
                        add_state(&mut p_next, x + 1);
                    }
                }
                RE_OP_ATSTART => {
                    if c_prev == RE_START {
                        add_state(&mut p_this, x + 1);
                    }
                }
                RE_OP_ATEND => {
                    if c == i64::from(RE_EOF) {
                        add_state(&mut p_this, x + 1);
                    }
                }
                RE_OP_ANY => {
                    if c != 0 {
                        add_state(&mut p_next, x + 1);
                    }
                }
                RE_OP_WORD => {
                    if re_word_char(c) {
                        add_state(&mut p_next, x + 1);
                    }
                }
                RE_OP_NOTWORD => {
                    if !re_word_char(c) && c != 0 {
                        add_state(&mut p_next, x + 1);
                    }
                }
                RE_OP_DIGIT => {
                    if re_digit_char(c) {
                        add_state(&mut p_next, x + 1);
                    }
                }
                RE_OP_NOTDIGIT => {
                    if !re_digit_char(c) && c != 0 {
                        add_state(&mut p_next, x + 1);
                    }
                }
                RE_OP_SPACE => {
                    if re_space_char(c) {
                        add_state(&mut p_next, x + 1);
                    }
                }
                RE_OP_NOTSPACE => {
                    if !re_space_char(c) && c != 0 {
                        add_state(&mut p_next, x + 1);
                    }
                }
                RE_OP_BOUNDARY => {
                    if re_word_char(c) != re_word_char(c_prev) {
                        add_state(&mut p_this, x + 1);
                    }
                }
                RE_OP_ANYSTAR => {
                    add_state(&mut p_next, x);
                    add_state(&mut p_this, x + 1);
                }
                RE_OP_FORK => {
                    add_state(&mut p_this, (x as i64 + i64::from(arg)) as usize);
                    add_state(&mut p_this, x + 1);
                }
                RE_OP_GOTO => {
                    add_state(&mut p_this, (x as i64 + i64::from(arg)) as usize);
                }
                RE_OP_ACCEPT => return true,
                op @ (RE_OP_CC_EXC | RE_OP_CC_INC) => {
                    if op == RE_OP_CC_EXC && c == 0 {
                        continue;
                    }
                    let n = arg as usize;
                    let mut hit = false;
                    let mut j = 1usize;
                    while j < n {
                        if re.a_op[x + j] == RE_OP_CC_VALUE {
                            if i64::from(re.a_arg[x + j]) == c {
                                hit = true;
                                break;
                            }
                        } else {
                            if i64::from(re.a_arg[x + j]) <= c && i64::from(re.a_arg[x + j + 1]) >= c {
                                hit = true;
                                break;
                            }
                            j += 1;
                        }
                        j += 1;
                    }
                    if op == RE_OP_CC_EXC {
                        hit = !hit;
                    }
                    if hit {
                        add_state(&mut p_next, x + n);
                    }
                }
                _ => {}
            }
        }
    }
    for &s in &p_next {
        let mut x = s;
        while re.a_op[x] == RE_OP_GOTO {
            x = (x as i64 + i64::from(re.a_arg[x])) as usize;
        }
        if re.a_op[x] == RE_OP_ACCEPT {
            return true;
        }
    }
    false
}

impl ReCompiled {
    fn n_state(&self) -> usize {
        self.a_op.len()
    }

    /// `re_resize()`
    fn resize(&mut self, n: usize) -> bool {
        if n > self.mx_alloc {
            self.err = Some("REGEXP pattern too big");
            return false;
        }
        self.n_alloc = n;
        true
    }

    /// `re_insert()`: returns the index (0 when the array could not grow).
    fn insert(&mut self, i_before: usize, op: u8, arg: i32) -> usize {
        if self.n_alloc <= self.n_state() && !self.resize(self.n_alloc * 2) {
            return 0;
        }
        self.a_op.insert(i_before, op);
        self.a_arg.insert(i_before, arg);
        i_before
    }

    fn append(&mut self, op: u8, arg: i32) -> usize {
        self.insert(self.n_state(), op, arg)
    }

    /// `re_append_range()` (`regexp.c:417`, trunk `5966891`): append character class range
    /// `c1..=c2` (unfolded endpoints) with caseless upper-case expansion when `no_case` is true.
    fn append_range(&mut self, mut c1: u32, mut c2: u32) {
        if self.no_case {
            if c1 > c2 || (c1 >= u32::from(b'A') && c2 <= u32::from(b'Z')) {
                c1 = re_fold(c1);
                c2 = re_fold(c2);
            } else if c1 <= u32::from(b'Z') && c2 >= u32::from(b'A') {
                self.append(RE_OP_CC_RANGE, re_fold(c1.max(u32::from(b'A'))) as i32);
                self.append(RE_OP_CC_RANGE, re_fold(c2.min(u32::from(b'Z'))) as i32);
            }
        }
        self.append(RE_OP_CC_RANGE, c1 as i32);
        self.append(RE_OP_CC_RANGE, c2 as i32);
    }

    /// `re_copy()`
    fn copy(&mut self, i_start: usize, n: usize) {
        if self.n_state() + n >= self.n_alloc && !self.resize(self.n_alloc * 2 + n) {
            return;
        }
        let ops: Vec<u8> = self.a_op[i_start..i_start + n].to_vec();
        let args: Vec<i32> = self.a_arg[i_start..i_start + n].to_vec();
        self.a_op.extend(ops);
        self.a_arg.extend(args);
    }
}

fn re_hex(c: u8, v: &mut i32) -> bool {
    let d = match c {
        b'0'..=b'9' => c - b'0',
        b'a'..=b'f' => c - b'a' + 10,
        b'A'..=b'F' => c - b'A' + 10,
        _ => return false,
    };
    *v = *v * 16 + i32::from(d);
    true
}

/// Compiler state: the pattern being read plus the program.
struct Compiler<'a> {
    re: ReCompiled,
    s_in: ReInput<'a>,
}

impl Compiler<'_> {
    fn peek(&self) -> u8 {
        self.s_in.z.get(self.s_in.i).copied().unwrap_or(0)
    }

    fn next(&mut self) -> u32 {
        next_char(self.re.no_case, &mut self.s_in)
    }

    /// `re_esc_char()`
    fn esc_char(&mut self) -> u32 {
        const Z_ESC: &[u8] = b"afnrtv\\()*.+?[$^{|}]-";
        const Z_TRANS: &[u8] = b"\x07\x0c\n\r\t\x0b";
        if self.s_in.i >= self.s_in.mx() {
            // (trunk e3a9db8) a pattern that ends with "\" is an error
            self.re.err = Some("unknown \\ escape");
            return 0;
        }
        let z = self.s_in.z;
        let i = self.s_in.i;
        let c = z[i];
        let mut v = 0i32;
        if c == b'u' && i + 4 < self.s_in.mx()
            && re_hex(z[i + 1], &mut v) && re_hex(z[i + 2], &mut v)
            && re_hex(z[i + 3], &mut v) && re_hex(z[i + 4], &mut v)
        {
            self.s_in.i += 5;
            return v as u32;
        }
        v = 0;
        if c == b'x' && i + 2 < self.s_in.mx() && re_hex(z[i + 1], &mut v) && re_hex(z[i + 2], &mut v) {
            self.s_in.i += 3;
            return v as u32;
        }
        match Z_ESC.iter().position(|&e| e == c) {
            Some(k) => {
                self.s_in.i += 1;
                u32::from(if k < 6 { Z_TRANS[k] } else { c })
            }
            None => {
                self.re.err = Some("unknown \\ escape");
                u32::from(c)
            }
        }
    }

    /// `re_subcompile_re()`
    fn subcompile_re(&mut self) -> Option<&'static str> {
        let i_start = self.re.n_state();
        if let Some(e) = self.subcompile_string() {
            return Some(e);
        }
        while self.peek() == b'|' {
            let i_end = self.re.n_state();
            self.re.insert(i_start, RE_OP_FORK, (i_end + 2 - i_start) as i32);
            let i_goto = self.re.append(RE_OP_GOTO, 0);
            self.s_in.i += 1;
            if let Some(e) = self.subcompile_string() {
                return Some(e);
            }
            let n = self.re.n_state();
            if let Some(a) = self.re.a_arg.get_mut(i_goto) {
                *a = (n - i_goto) as i32;
            }
        }
        None
    }

    /// `re_end_quantifier(p, iPrev)` (regexp.c, trunk cde531c): a quantifier has just been
    /// applied to the term that begins at opcode `iPrev`. Skip a "?" that makes it non-greedy;
    /// return `iPrev`, so that a further quantifier applies to the whole quantified term.
    fn end_quantifier(&mut self, i_prev: i64) -> i64 {
        if self.peek() == b'?' {
            self.s_in.i += 1;
        }
        i_prev
    }

    /// `re_subcompile_string()`
    fn subcompile_string(&mut self) -> Option<&'static str> {
        let mut i_prev: i64 = -1;
        loop {
            let c = self.next();
            if c == 0 {
                break;
            }
            let mut i_start = self.re.n_state() as i64;
            match c {
                0x7c | 0x29 => {
                    // '|' and ')'
                    self.s_in.i -= 1;
                    return None;
                }
                0x28 => {
                    // '('
                    if self.re.n_depth >= RE_MAX_DEPTH {
                        return Some("REGEXP pattern nested too deep");
                    }
                    self.re.n_depth += 1;
                    let z_err = self.subcompile_re();
                    self.re.n_depth -= 1;
                    if let Some(e) = z_err {
                        return Some(e);
                    }
                    if self.peek() != b')' {
                        return Some("unmatched '('");
                    }
                    self.s_in.i += 1;
                }
                0x2e => {
                    // '.'
                    if self.peek() == b'*' {
                        self.re.append(RE_OP_ANYSTAR, 0);
                        self.s_in.i += 1;
                    } else {
                        self.re.append(RE_OP_ANY, 0);
                    }
                }
                0x2a => {
                    // '*'
                    if i_prev < 0 {
                        return Some("'*' without operand");
                    }
                    let ip = i_prev as usize;
                    let n = self.re.n_state();
                    self.re.insert(ip, RE_OP_GOTO, (n - ip + 1) as i32);
                    let n = self.re.n_state() as i64;
                    self.re.append(RE_OP_FORK, (i_prev - n + 1) as i32);
                    i_start = self.end_quantifier(i_prev);
                }
                0x2b => {
                    // '+'
                    if i_prev < 0 {
                        return Some("'+' without operand");
                    }
                    let n = self.re.n_state() as i64;
                    self.re.append(RE_OP_FORK, (i_prev - n) as i32);
                    i_start = self.end_quantifier(i_prev);
                }
                0x3f => {
                    // '?'
                    if i_prev < 0 {
                        return Some("'?' without operand");
                    }
                    let ip = i_prev as usize;
                    let n = self.re.n_state();
                    self.re.insert(ip, RE_OP_FORK, (n - ip + 1) as i32);
                    i_start = self.end_quantifier(i_prev);
                }
                0x24 => {
                    // '$' (trunk 3e5b45b)
                    self.re.append(RE_OP_ATEND, 0);
                }
                0x5e => {
                    self.re.append(RE_OP_ATSTART, 0);
                }
                0x7b => {
                    // '{'
                    if i_prev < 0 {
                        return Some("'{m,n}' without operand");
                    }
                    let (mut m, mut n): (usize, usize) = (0, 0);
                    let mut b_open = false; // True for the open-ended form X{m,} (trunk 3e5b45b)
                    let mut c = self.peek();
                    while c.is_ascii_digit() {
                        m = m * 10 + usize::from(c - b'0');
                        if m * 2 > self.re.mx_alloc {
                            return Some("REGEXP pattern too big");
                        }
                        self.s_in.i += 1;
                        c = self.peek();
                    }
                    n = n.max(m);
                    if c == b',' {
                        self.s_in.i += 1;
                        n = 0;
                        if self.peek() == b'}' {
                            b_open = true;
                        }
                        c = self.peek();
                        while c.is_ascii_digit() {
                            n = n * 10 + usize::from(c - b'0');
                            if n * 2 > self.re.mx_alloc {
                                return Some("REGEXP pattern too big");
                            }
                            self.s_in.i += 1;
                            c = self.peek();
                        }
                    }
                    if c != b'}' {
                        return Some("unmatched '{'");
                    }
                    if !b_open && n < m {
                        return Some("n less than m in '{m,n}'");
                    }
                    self.s_in.i += 1;
                    i_start = self.end_quantifier(i_prev);
                    let mut ip = i_prev as usize;
                    let sz = self.re.n_state() - ip;
                    if m == 0 && b_open {
                        // X{0,} is the same as X*
                        self.re.insert(ip, RE_OP_GOTO, (sz + 1) as i32);
                        self.re.append(RE_OP_FORK, -(sz as i32));
                    } else {
                        if m == 0 {
                            if n == 0 {
                                return Some("both m and n are zero in '{m,n}'");
                            }
                            self.re.insert(ip, RE_OP_FORK, (sz + 1) as i32);
                            ip += 1;
                            n -= 1;
                        } else {
                            for _ in 1..m {
                                self.re.copy(ip, sz);
                            }
                        }
                        for _ in m..n {
                            self.re.append(RE_OP_FORK, (sz + 1) as i32);
                            self.re.copy(ip, sz);
                        }
                        if b_open {
                            self.re.append(RE_OP_FORK, -(sz as i32));
                        }
                    }
                }
                0x5b => {
                    // '['
                    let i_first = self.re.n_state();
                    if self.peek() == b'^' {
                        self.re.append(RE_OP_CC_EXC, 0);
                        self.s_in.i += 1;
                    } else {
                        self.re.append(RE_OP_CC_INC, 0);
                    }
                    let mut c;
                    loop {
                        // regexp.c:666 (trunk 5966891): read unfolded chars in `[...]`.
                        c = re_next_char(&mut self.s_in);
                        if c == 0 {
                            break;
                        }
                        if c == u32::from(b'[') && self.peek() == b':' {
                            return Some("POSIX character classes not supported");
                        }
                        if c == u32::from(b'\\') {
                            c = self.esc_char();
                        }
                        // regexp.c:671 (trunk bf88bc5): trailing '-' before ']' is literal.
                        if self.peek() == b'-'
                            && self.s_in.i + 1 < self.s_in.mx()
                            && self.s_in.z[self.s_in.i + 1] != b']'
                        {
                            let c1 = c;
                            self.s_in.i += 1;
                            c = re_next_char(&mut self.s_in);
                            if c == u32::from(b'\\') {
                                c = self.esc_char();
                            }
                            self.re.append_range(c1, c);
                        } else {
                            let ch = if self.re.no_case { re_fold(c) } else { c };
                            self.re.append(RE_OP_CC_VALUE, ch as i32);
                        }
                        if self.peek() == b']' {
                            self.s_in.i += 1;
                            break;
                        }
                    }
                    if c == 0 {
                        return Some("unclosed '['");
                    }
                    let n = self.re.n_state();
                    if n > i_first {
                        self.re.a_arg[i_first] = (n - i_first) as i32;
                    }
                }
                0x5c => {
                    // '\\'
                    let special = match self.peek() {
                        b'b' => RE_OP_BOUNDARY,
                        b'd' => RE_OP_DIGIT,
                        b'D' => RE_OP_NOTDIGIT,
                        b's' => RE_OP_SPACE,
                        b'S' => RE_OP_NOTSPACE,
                        b'w' => RE_OP_WORD,
                        b'W' => RE_OP_NOTWORD,
                        _ => 0,
                    };
                    if special != 0 {
                        self.s_in.i += 1;
                        self.re.append(special, 0);
                    } else {
                        let c = self.esc_char();
                        let ch = if self.re.no_case { re_fold(c) } else { c };
                        self.re.append(RE_OP_MATCH, ch as i32);
                    }
                }
                _ => {
                    self.re.append(RE_OP_MATCH, c as i32);
                }
            }
            i_prev = i_start;
        }
        None
    }
}

/// `re_compile()`: the program, or C's error message.
fn re_compile(z_in: &[u8], mx_re: usize, no_case: bool) -> std::result::Result<ReCompiled, &'static str> {
    let mut re = ReCompiled {
        a_op: Vec::new(),
        a_arg: Vec::new(),
        no_case,
        z_init: Vec::new(),
        mx_alloc: mx_re,
        n_depth: 0,
        n_alloc: 0,
        err: None,
    };
    if !re.resize(30) {
        return Err(re.err.unwrap_or("out of memory"));
    }
    // (trunk 3e5b45b) the initial ".*" is always appended; see below for "^"
    re.append(RE_OP_ANYSTAR, 0);
    let mut comp = Compiler { re, s_in: ReInput { z: z_in, i: 0 } };
    if let Some(e) = comp.subcompile_re() {
        return Err(e);
    }
    if comp.s_in.i < comp.s_in.mx() {
        return Err("unrecognized character");
    }
    let mut re = comp.re;
    re.append(RE_OP_ACCEPT, 0);

    // If the regex begins with "^" and has no "|" at the top level, then the whole regex is
    // anchored at the start of the input and the initial ".*" is not needed. Convert it into
    // a no-op so that re_match() can stop as soon as the start of the input fails to match.
    // A "|" at the top level would have caused a FORK to be inserted at aOp[1], so
    // aOp[1]==RE_OP_ATSTART is sufficient. Do not remove the initial "^" itself, as there
    // might be jumps back to it, as in "^+". (trunk 3e5b45b)
    if re.a_op.get(1) == Some(&RE_OP_ATSTART) {
        re.a_op[0] = RE_OP_GOTO;
        re.a_arg[0] = 1;
    }
    if re.a_op[0] == RE_OP_ANYSTAR && !no_case {
        let mut i = 1;
        while re.z_init.len() < 12 - 2 && re.a_op.get(i) == Some(&RE_OP_MATCH) {
            let x = re.a_arg[i] as u32;
            if x <= 0x7f {
                re.z_init.push(x as u8);
            } else if x <= 0x7ff {
                re.z_init.push((0xc0 | (x >> 6)) as u8);
                re.z_init.push((0x80 | (x & 0x3f)) as u8);
            } else if x <= 0xffff {
                re.z_init.push((0xe0 | (x >> 12)) as u8);
                re.z_init.push((0x80 | ((x >> 6) & 0x3f)) as u8);
                re.z_init.push((0x80 | (x & 0x3f)) as u8);
            } else {
                break;
            }
            i += 1;
        }
        if re.z_init.last() == Some(&0) {
            re.z_init.pop();
        }
    }
    match re.err {
        Some(e) => Err(e),
        None => Ok(re),
    }
}

/// The bytes `sqlite3_value_text()` gives, up to the first NUL (C reads them with strlen).
fn value_cstr(v: &RuntimeValue) -> Option<Vec<u8>> {
    let mut bytes = match &v.value {
        Value::Null => return None,
        Value::Text(s) => v.raw_utf8_text().map_or_else(|| s.as_bytes().to_vec(), <[u8]>::to_vec),
        Value::Blob(b) => b.clone(),
        other => other.to_text_lossy().into_bytes(),
    };
    if let Some(nul) = bytes.iter().position(|&b| b == 0) {
        bytes.truncate(nul);
    }
    Some(bytes)
}

/// `re_compile(&pRe, zPattern, mxRe, 0)` followed by `re_match(pRe, zText, -1)`, as the
/// CLI's `.check --regexp` runs them: the match result, or C's compile error message.
pub fn re_compile_and_match(pattern: &[u8], text: &[u8], mx_re: usize) -> std::result::Result<bool, &'static str> {
    let re = re_compile(pattern, mx_re, false)?;
    Ok(re_match(&re, text))
}

/// `re_sql_func()`
fn re_sql_func(args: &[RuntimeValue], no_case: bool) -> Result<RuntimeValue> {
    let mx_len = crate::execution_context::current_like_pattern_limit();
    let pattern_bytes = match &args[0].value {
        Value::Null => return Ok(RuntimeValue::null()),
        Value::Text(s) => args[0].raw_utf8_text().map_or(s.len(), <[u8]>::len),
        Value::Blob(b) => b.len(),
        other => other.to_text_lossy().len(),
    };
    let Some(pattern) = value_cstr(&args[0]) else { return Ok(RuntimeValue::null()) };
    let compiled = if pattern_bytes as i64 > i64::from(mx_len) {
        Err("REGEXP pattern too big")
    } else {
        re_compile(&pattern, 75 + mx_len.max(0) as usize / 2, no_case)
    };
    let re = compiled.map_err(|e| SqliteError::new(ErrorCode::Error, e))?;
    match value_cstr(&args[1]) {
        Some(s) => Ok(RuntimeValue::plain(Value::Integer(i64::from(re_match(&re, &s))))),
        None => Ok(RuntimeValue::null()),
    }
}

/// `sqlite3_regexp_init()`
pub fn register_regexp(conn: &Connection) -> Result<()> {
    let flags = FunctionFlags::INNOCUOUS | FunctionFlags::DETERMINISTIC;
    conn.create_scalar_function("regexp", 2, flags, |args| re_sql_func(args, false))?;
    conn.create_scalar_function("regexpi", 2, flags, |args| re_sql_func(args, true))?;
    Ok(())
}
