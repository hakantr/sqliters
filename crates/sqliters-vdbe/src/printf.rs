//! The `printf()` / `format()` SQL function: a port of `sqlite3_str_vappendf` (printf.c) as it
//! runs with `SQLITE_PRINTF_SQLFUNC` (arguments come from SQL values).
//!
//! Everything works on bytes like the C routine does: width and precision count bytes unless
//! the `!` flag is given, strings end at the first NUL, floating point conversions go through
//! [`sqliters_types::fp_decode`] (`sqlite3FpDecode`).
#![forbid(unsafe_code)]

use sqliters_types::{Value, fp_decode};

/// `SQLITE_MAX_LENGTH`: the accumulator limit of [`sqlite_printf`] (`mxAlloc` of a `StrAccum` made
/// without a database connection, printf.c:1471); SQL functions pass the connection's
/// `SQLITE_LIMIT_LENGTH` to [`sqlite_printf_limited`].
const MX_ALLOC: usize = 1_000_000_000;

/// Failure of [`sqlite_printf`] / [`sqlite_printf_limited`] (`SQLITE_TOOBIG` vs `SQLITE_NOMEM`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrintfError {
    TooBig,
    NoMem,
}

/// `SQLITE_TOOBIG`, `SQLITE_NOMEM` as stored in `StrAccum.accError`.
pub const ACC_TOOBIG: u8 = 18;
pub const ACC_NOMEM: u8 = 7;
/// `SQLITE_PRINT_BUF_SIZE`: size of the stack buffer `zBase` of `sqlite3VMPrintf`/`sqlite3_mprintf`.
pub const SQLITE_PRINT_BUF_SIZE: usize = 70;
/// `SQLITE_PRINTF_INTERNAL` (printf.c: enables `%T`, `%S`).
pub const SQLITE_PRINTF_INTERNAL: u8 = 0x01;

/// `StrAccum` / `sqlite3_str` (sqliteInt.h, printf.c:1221-1330): `z_text` holds `zText[0..nChar]`
/// (`nChar` is its length), `n_alloc` is `nAlloc`, `mx_alloc` is `mxAlloc`, `acc_error` is `accError`.
///
/// THE ONE ALLOCATOR-DEPENDENT POINT (`limit-uzunluk-ayirici`, docs/tasarim/uzunluk-siniri.md): after
/// the allocation C runs `p->nAlloc = sqlite3DbMallocSize(p->db, zNew)` (printf.c:1256), the size of
/// the lookaside slot or of `malloc_usable_size()`. Here [`StrAccum::enlarge`] sets
/// `n_alloc = szNew`, the size really reserved by `try_reserve_exact()`; nothing else about the
/// allocator is imitated.
#[derive(Debug)]
pub struct StrAccum {
    z_text: Vec<u8>,
    n_alloc: usize,
    mx_alloc: usize,
    pub acc_error: u8,
    pub printf_flags: u8,
    guard: sqliters_types::membudget::MemGuard,
}

impl Clone for StrAccum {
    fn clone(&self) -> Self {
        let mut z_text = Vec::new();
        let mut guard = sqliters_types::membudget::MemGuard::none();
        let mut acc_error = self.acc_error;
        if !self.z_text.is_empty() {
            if self.guard.bytes() > 0 {
                match sqliters_types::membudget::try_alloc_bytes(
                    self.z_text.len(),
                    sqliters_types::membudget::Kind::Heap,
                ) {
                    Ok((mut v, g)) => {
                        v.extend_from_slice(&self.z_text);
                        z_text = v;
                        guard = g;
                    }
                    Err(_) => {
                        acc_error = ACC_NOMEM;
                    }
                }
            } else {
                z_text = self.z_text.clone();
            }
        }
        StrAccum {
            z_text,
            n_alloc: self.n_alloc,
            mx_alloc: self.mx_alloc,
            acc_error,
            printf_flags: self.printf_flags,
            guard,
        }
    }
}

impl StrAccum {
    /// `sqlite3StrAccumInit(p, db, zBase, n, mx)`: `n` is the size of the initial buffer `zBase`.
    pub fn new(n_base: usize, mx_alloc: usize) -> StrAccum {
        StrAccum {
            // (the Rust buffer starts with room for the first small appends; `n_alloc` stays C's
            // `n`, so no decision of printf.c depends on this capacity)
            z_text: Vec::with_capacity(n_base.max(48)),
            n_alloc: n_base,
            mx_alloc,
            acc_error: 0,
            printf_flags: 0,
            guard: sqliters_types::membudget::MemGuard::none(),
        }
    }
    /// `sqlite3_str_new(db)` (printf.c:1467): `mxAlloc` = `aLimit[SQLITE_LIMIT_LENGTH]`, no `zBase`.
    pub fn str_new(limit_length: Option<usize>) -> StrAccum {
        StrAccum::new(0, limit_length.unwrap_or(1_000_000_000))
    }
    /// `sqlite3VMPrintf` / `sqlite3MPrintf` (printf.c:1479-1488): `zBase[70]`,
    /// `mxAlloc = aLimit[SQLITE_LIMIT_LENGTH]`, `SQLITE_PRINTF_INTERNAL`.
    pub fn for_vmprintf(limit_length: usize) -> StrAccum {
        let mut a = StrAccum::new(SQLITE_PRINT_BUF_SIZE, limit_length);
        a.printf_flags = SQLITE_PRINTF_INTERNAL;
        a
    }
    /// `sqlite3_mprintf` (printf.c:1529): `zBase[70]`, `mxAlloc = SQLITE_MAX_LENGTH`, no internal conversions.
    pub fn for_mprintf() -> StrAccum {
        StrAccum::new(SQLITE_PRINT_BUF_SIZE, MX_ALLOC)
    }
    pub fn n_char(&self) -> usize {
        self.z_text.len()
    }
    /// `p->mxAlloc = n` (groupConcatStep, func.c:2304; groupConcatInverse, func.c:2397).
    pub fn set_mx_alloc(&mut self, n: usize) {
        self.mx_alloc = n;
    }
    /// groupConcatInverse (func.c:2390-2395): drop `n` bytes at the front of the text
    /// (`nChar = 0` when `n >= nChar`, else `nChar -= n; memmove`); `nAlloc` and `accError` stay.
    pub fn remove_front(&mut self, n: usize) {
        if n >= self.z_text.len() {
            self.z_text.clear();
        } else {
            self.z_text.drain(..n);
        }
    }
    pub fn n_alloc(&self) -> usize {
        self.n_alloc
    }
    pub fn mx_alloc(&self) -> usize {
        self.mx_alloc
    }
    /// `sqlite3_str_value()`
    pub fn value(&self) -> &[u8] {
        &self.z_text
    }
    /// `sqlite3_str_errcode()`
    pub fn errcode(&self) -> u8 {
        self.acc_error
    }
    /// printfTempBuf() (printf.c:163-172): a temporary buffer of `n` bytes is refused (TOOBIG) when
    /// `n>nAlloc && n>mxAlloc`; true when the rendering must stop.
    fn temp_buf_too_big(&mut self, n: u64) -> bool {
        if self.acc_error != 0 {
            return true;
        }
        if n > self.n_alloc as u64 && n > self.mx_alloc as u64 {
            self.set_error(ACC_TOOBIG);
            return true;
        }
        false
    }
    /// `sqlite3_str_reset()` (printf.c): free the text, `nAlloc = nChar = 0`.
    pub fn reset(&mut self) {
        self.n_alloc = 0;
        self.z_text = Vec::new();
        self.guard = sqliters_types::membudget::MemGuard::none();
    }
    /// `sqlite3StrAccumSetError()` (printf.c:138-143). `sqlite3ErrorToParser()` (util.c:280) is the
    /// caller's part: it needs the `Parse` (see `acc_error == ACC_TOOBIG`).
    pub fn set_error(&mut self, e_error: u8) {
        self.acc_error = e_error;
        if self.mx_alloc != 0 {
            self.reset();
        }
    }
    /// `sqlite3StrAccumEnlarge(p, N)` (printf.c:1221-1264): returns the number of bytes that can be
    /// accepted after the attempted enlargement (possibly zero).
    pub fn enlarge(&mut self, n: usize) -> usize {
        if self.acc_error != 0 {
            return 0;
        }
        let n_char = self.z_text.len();
        if self.mx_alloc == 0 {
            self.set_error(ACC_TOOBIG);
            return self.n_alloc.saturating_sub(n_char + 1);
        }
        let mut sz_new = n_char.saturating_add(n).saturating_add(1);
        if sz_new.saturating_add(n_char) <= self.mx_alloc {
            // Force exponential buffer size growth as long as it does not overflow, to avoid
            // having to call this routine too often.
            sz_new += n_char;
        }
        if sz_new > self.mx_alloc {
            self.reset();
            self.set_error(ACC_TOOBIG);
            return 0;
        }
        let Ok(new_guard) =
            sqliters_types::membudget::charge(sz_new, sqliters_types::membudget::Kind::Heap)
        else {
            self.reset();
            self.set_error(ACC_NOMEM);
            return 0;
        };
        if self.z_text.try_reserve_exact(sz_new - n_char).is_err() {
            self.reset();
            self.set_error(ACC_NOMEM);
            return 0;
        }
        self.guard = new_guard;
        // printf.c:1256 `p->nAlloc = sqlite3DbMallocSize(p->db, zNew)`: the only allocator-dependent
        // line; the block really reserved has `szNew` bytes (see the type documentation).
        self.n_alloc = sz_new;
        n
    }
    /// `sqlite3_str_append(p, z, N)` (printf.c:1280-1302), also `sqlite3StrAppend64`.
    #[inline]
    pub fn append(&mut self, z: &[u8]) {
        let n = z.len();
        if self.z_text.len().saturating_add(n) >= self.n_alloc {
            let got = self.enlarge(n);
            if got > 0 {
                self.z_text.extend_from_slice(&z[..got.min(n)]);
            }
        } else {
            self.z_text.extend_from_slice(z);
        }
    }
    /// `sqlite3_str_appendchar(p, N, c)` / `sqlite3StrAppendchar64`.
    pub fn append_char(&mut self, n: i64, c: u8) {
        if n <= 0 {
            return;
        }
        let mut n = usize::try_from(n).unwrap_or(usize::MAX);
        if self.z_text.len().saturating_add(n) >= self.n_alloc {
            n = self.enlarge(n);
            if n == 0 {
                return;
            }
        }
        let len = self.z_text.len();
        self.z_text.resize(len + n, c);
    }
    /// `sqlite3StrAccumEnlargeIfNeeded(p, N)` (printf.c:1268-1272), used before direct writes.
    /// Returns true when the accumulator is in its error state.
    pub fn enlarge_if_needed(&mut self, n: usize) -> bool {
        if n.saturating_add(self.z_text.len()) >= self.n_alloc {
            self.enlarge(n);
        }
        self.acc_error != 0
    }
    /// `sqlite3StrAccumFinish(p)` (printf.c:1354-1365): the text, or `Err(accError)` when C
    /// returns NULL because the accumulator failed (`sqlite3_str_reset` freed the text; with
    /// `mxAlloc==0` the truncated text stays).
    pub fn finish(mut self) -> Result<Vec<u8>, u8> {
        if self.acc_error != 0 && self.mx_alloc != 0 {
            return Err(self.acc_error);
        }
        Ok(std::mem::take(&mut self.z_text))
    }
}

/// A variadic argument of an internal `sqlite3MPrintf`/`sqlite3ErrorMsg` call: text for `%s %q %Q %w %T %z`,
/// an integer for `%d %u %c`.
pub trait PfArg {
    fn pf(&self) -> Value;
}
impl PfArg for str {
    fn pf(&self) -> Value {
        Value::RawText(self.as_bytes().to_vec())
    }
}
impl PfArg for String {
    fn pf(&self) -> Value {
        Value::RawText(self.as_bytes().to_vec())
    }
}
impl PfArg for [u8] {
    fn pf(&self) -> Value {
        Value::RawText(self.to_vec())
    }
}
impl PfArg for Vec<u8> {
    fn pf(&self) -> Value {
        Value::RawText(self.clone())
    }
}
impl PfArg for Option<String> {
    fn pf(&self) -> Value {
        self.as_ref().map_or(Value::Null, |s| s.pf())
    }
}
impl PfArg for Option<Vec<u8>> {
    fn pf(&self) -> Value {
        self.as_ref().map_or(Value::Null, |s| s.pf())
    }
}
impl PfArg for Option<&str> {
    fn pf(&self) -> Value {
        self.map_or(Value::Null, |s| s.pf())
    }
}
impl PfArg for Value {
    fn pf(&self) -> Value {
        self.clone()
    }
}
macro_rules! pf_int {
    ($($t:ty),*) => {$(impl PfArg for $t { fn pf(&self) -> Value { Value::Integer(*self as i64) } })*};
}
pf_int!(i8, i16, i32, i64, isize, u8, u16, u32, u64, usize);
impl<T: PfArg + ?Sized> PfArg for &T {
    fn pf(&self) -> Value {
        (**self).pf()
    }
}
/// A format with its variadic arguments, kept apart so the message can be given to
/// `sqlite3ErrorMsg()` later (`Parse::error_msg*`).
pub struct PfMsg {
    pub fmt: &'static str,
    pub args: Vec<Value>,
}
pub fn pfmsg<const N: usize>(fmt: &'static str, args: [Value; N]) -> PfMsg {
    PfMsg { fmt, args: args.into() }
}
/// `pf![a, b]`: the argument array of an internal printf call.
#[macro_export]
macro_rules! pf {
    ($($a:expr),* $(,)?) => { [$($crate::printf::PfArg::pf(&$a)),*] };
}

struct Args<'a> {
    args: &'a [Value],
    used: usize,
}

/// `sqlite3_value_text()` of an argument as C sees it: bytes up to the first NUL.
fn c_text(v: &Value) -> Option<std::borrow::Cow<'_, [u8]>> {
    fn cut(b: &[u8]) -> &[u8] {
        match b.iter().position(|&c| c == 0) {
            Some(p) => &b[..p],
            None => b,
        }
    }
    match v {
        Value::Null => None,
        Value::Integer(i) => Some(std::borrow::Cow::Owned(i.to_string().into_bytes())),
        Value::Real(r) => Some(std::borrow::Cow::Owned(
            sqliters_types::real_to_text(*r).into_bytes(),
        )),
        Value::Text(s) => Some(std::borrow::Cow::Borrowed(cut(s.as_bytes()))),
        Value::Blob(b) | Value::RawText(b) => Some(std::borrow::Cow::Borrowed(cut(b))),
    }
}

impl<'a> Args<'a> {
    fn int(&mut self) -> i64 {
        match self.args.get(self.used) {
            Some(v) => {
                self.used += 1;
                v.to_integer_lossy()
            }
            None => 0,
        }
    }
    fn double(&mut self) -> f64 {
        match self.args.get(self.used) {
            Some(v) => {
                self.used += 1;
                v.to_real_lossy()
            }
            None => 0.0,
        }
    }
    /// The argument's bytes without cutting at a NUL (`%T`: `pToken->n` bytes).
    fn raw(&mut self) -> Option<std::borrow::Cow<'a, [u8]>> {
        match self.args.get(self.used) {
            Some(Value::Text(s)) => {
                self.used += 1;
                Some(std::borrow::Cow::Borrowed(s.as_bytes()))
            }
            Some(Value::Blob(b)) | Some(Value::RawText(b)) => {
                self.used += 1;
                Some(std::borrow::Cow::Borrowed(&b[..]))
            }
            _ => self.text(),
        }
    }
    fn text(&mut self) -> Option<std::borrow::Cow<'a, [u8]>> {
        match self.args.get(self.used) {
            Some(v) => {
                self.used += 1;
                c_text(v)
            }
            None => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Et {
    Radix,
    Float,
    Exp,
    Generic,
    Size,
    Str,
    DynStr,
    Token,
    Percent,
    CharX,
    EscQ,
    EscBigQ,
    Pointer,
    EscW,
    Ordinal,
    Decimal,
    EscJ,
    EscBigJ,
    Invalid,
}

/// `(type, base, signed, uppercase digits / exponent letter, alt-form prefix)` of `fmtinfo[]`.
fn fmt_info(c: u8) -> (Et, u64, bool, bool, &'static [u8]) {
    match c {
        b'd' | b'i' => (Et::Decimal, 10, true, true, b""),
        b'u' => (Et::Decimal, 10, false, true, b""),
        b'e' => (Et::Exp, 0, true, false, b""),
        b'E' => (Et::Exp, 0, true, true, b""),
        b'f' => (Et::Float, 0, true, true, b""),
        b'g' => (Et::Generic, 0, true, false, b""),
        b'G' => (Et::Generic, 0, true, true, b""),
        b'j' => (Et::EscJ, 0, false, true, b""),
        b'J' => (Et::EscBigJ, 0, false, true, b""),
        b'Q' => (Et::EscBigQ, 0, false, true, b""),
        b'q' => (Et::EscQ, 0, false, true, b""),
        b'w' => (Et::EscW, 0, false, true, b""),
        b'p' => (Et::Pointer, 16, false, true, b"0x"),
        b'n' => (Et::Size, 0, false, true, b""),
        b'o' => (Et::Radix, 8, false, true, b"0"),
        b'x' => (Et::Radix, 16, false, false, b"0x"),
        b'X' => (Et::Radix, 16, false, true, b"0X"),
        b'%' => (Et::Percent, 0, false, true, b""),
        b'r' => (Et::Ordinal, 10, true, true, b""),
        b's' => (Et::Str, 0, false, true, b""),
        b'z' => (Et::DynStr, 0, false, true, b""),
        b'T' => (Et::Token, 0, false, true, b""),
        b'c' => (Et::CharX, 0, false, true, b""),
        // 'S' and 'T' are internal-only conversions: they end the rendering like an
        // unknown conversion does.
        _ => (Et::Invalid, 0, false, true, b""),
    }
}

/// Adds to `width` one for every UTF-8 continuation byte of `z` (the `!` flag: width in
/// characters).
fn adjust_width_for_utf8(altform2: bool, width: &mut i64, z: &[u8]) {
    if altform2 && *width > 0 {
        for &b in z {
            if b & 0xc0 == 0x80 {
                *width += 1;
            }
        }
    }
}

fn escape_sql_bytes(input: &[u8], q: u8, need_quote: u8, alternate: bool) -> Vec<u8> {
    const DIGITS_LOWER: &[u8; 16] = b"0123456789abcdef";
    let mut z: Vec<u8> = Vec::with_capacity(input.len() + 16);
    if need_quote == 2 {
        z.extend_from_slice(b"unistr('");
    } else if need_quote == 1 {
        z.push(b'\'');
    }
    for &ch in input {
        z.push(ch);
        if ch == q {
            z.push(ch);
        } else if alternate {
            if ch == b'\\' {
                z.push(b'\\');
            } else if ch <= 0x1f {
                z.pop();
                z.extend_from_slice(b"\\u00");
                z.push(if ch >= 0x10 { b'1' } else { b'0' });
                z.push(DIGITS_LOWER[(ch & 0xf) as usize]);
            }
        }
    }
    if need_quote != 0 {
        z.push(b'\'');
        if need_quote == 2 {
            z.push(b')');
        }
    }
    z
}

/// Renders `fmt` with `args` exactly as the `printf()` SQL function of C SQLite does.
/// `fmt` ends at its first NUL byte.
pub fn sqlite_printf(fmt: &[u8], args: &[Value]) -> Result<Vec<u8>, PrintfError> {
    sqlite_printf_limited(fmt, args, MX_ALLOC)
}

/// [`sqlite_printf`] with the accumulator limit `mx_alloc` (func.c:329 `printfFunc`:
/// `sqlite3StrAccumInit(&str, db, 0, 0, db->aLimit[SQLITE_LIMIT_LENGTH])`).
pub fn sqlite_printf_limited(fmt: &[u8], args: &[Value], mx_alloc: usize) -> Result<Vec<u8>, PrintfError> {
    let mut acc = StrAccum::new(0, mx_alloc);
    str_vappendf(&mut acc, fmt, args);
    acc.finish().map_err(|e| {
        if e == ACC_NOMEM {
            PrintfError::NoMem
        } else {
            PrintfError::TooBig
        }
    })
}

/// `sqlite3VMPrintf(db, zFormat, ...)` / `sqlite3MPrintf` (printf.c:1479-1498) with `args` standing for
/// the variadic arguments: internal conversions (`%q %Q %w %T %S %z`), `zBase[70]`,
/// `mxAlloc = aLimit[SQLITE_LIMIT_LENGTH]`. `Err(ACC_TOOBIG)` is C's NULL result after
/// `sqlite3StrAccumSetError(TOOBIG)`; the caller owes `sqlite3ErrorToParser(db, SQLITE_TOOBIG)`.
pub fn sqlite3_vmprintf(fmt: &[u8], args: &[Value], limit_length: usize) -> Result<Vec<u8>, u8> {
    let mut acc = StrAccum::for_vmprintf(limit_length);
    str_vappendf(&mut acc, fmt, args);
    acc.finish()
}

/// `sqlite3VdbeError(p, fmt, ...)` / `sqlite3ErrorWithMsg(db, rc, fmt, ...)` / `sqlite3MPrintf(db, ...)` for the
/// runtime and the API (vdbeaux.c:59-65, util.c:197-212): the message is `sqlite3VMPrintf()` of `fmt` under
/// `limit_length` (`aLimit[SQLITE_LIMIT_LENGTH]`); TOOBIG leaves it NULL and the error text is then
/// `sqlite3ErrStr(rc)` (`sqlite3VdbeTransferError`, `sqlite3_errmsg`). Returns the message as text.
pub fn db_message(fmt: &[u8], args: &[Value], limit_length: i32, code: sqliters_types::ErrorCode) -> String {
    match sqlite3_vmprintf(fmt, args, usize::try_from(limit_length).unwrap_or(0)) {
        Ok(b) => String::from_utf8(b).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()),
        Err(_) => code.as_str().to_owned(),
    }
}

/// `sqlite3_snprintf(n, zBuf, zFormat, ...)` (printf.c:1613-1631): `StrAccum` over a fixed `n`-byte buffer with
/// `mxAlloc==0`, so output beyond `n-1` bytes is cut (the accumulator stops at `nAlloc-1`, printf.c:1241-1246).
pub fn sqlite3_snprintf(n: usize, fmt: &[u8], args: &[Value]) -> Vec<u8> {
    if n == 0 {
        return Vec::new();
    }
    let mut acc = StrAccum::new(n, 0);
    str_vappendf(&mut acc, fmt, args);
    acc.finish().unwrap_or_default()
}

/// `sqlite3_mprintf(zFormat, ...)` (printf.c:1519-1535): `zBase[70]`, `mxAlloc = SQLITE_MAX_LENGTH`, no
/// internal conversions; `None` is C's NULL.
pub fn sqlite3_mprintf(fmt: &[u8], args: &[Value]) -> Option<Vec<u8>> {
    let mut acc = StrAccum::for_mprintf();
    str_vappendf(&mut acc, fmt, args);
    acc.finish().ok()
}

/// `sqlite3_str_vappendf(pAccum, zFormat, ap)` (printf.c:420-1160): the text rendered into `acc`.
pub fn str_vappendf(acc: &mut StrAccum, fmt: &[u8], args: &[Value]) {
    const DIGITS_UPPER: &[u8; 16] = b"0123456789ABCDEF";
    const DIGITS_LOWER: &[u8; 16] = b"0123456789abcdef";
    let fmt = match fmt.iter().position(|&c| c == 0) {
        Some(p) => &fmt[..p],
        None => fmt,
    };
    let n = fmt.len();
    let at = |i: usize| -> u8 { if i < n { fmt[i] } else { 0 } };
    let mut a = Args { args, used: 0 };
    let mut i = 0usize;
    'outer: while i < n {
        if fmt[i] != b'%' {
            let start = i;
            while i < n && fmt[i] != b'%' {
                i += 1;
            }
            acc.append(&fmt[start..i]);
            if i >= n {
                break;
            }
        }
        i += 1;
        let mut c = at(i);
        if c == 0 {
            acc.append(b"%");
            break;
        }
        let mut left_justify = false;
        let mut flag_prefix = 0u8;
        let mut alternate = false;
        let mut altform2 = false;
        let mut zeropad = false;
        let mut thousand = false;
        let mut width: i64 = 0;
        let mut precision: i64 = -1;
        loop {
            let mut done = false;
            match c {
                b'-' => left_justify = true,
                b'+' => flag_prefix = b'+',
                b' ' => flag_prefix = b' ',
                b'#' => alternate = true,
                b'!' => altform2 = true,
                b'0' => zeropad = true,
                b',' => thousand = true,
                b'l' => {
                    i += 1;
                    c = at(i);
                    if c == b'l' {
                        i += 1;
                        c = at(i);
                    }
                    done = true;
                }
                b'1'..=b'9' => {
                    let mut wx = u32::from(c - b'0');
                    loop {
                        i += 1;
                        c = at(i);
                        if c.is_ascii_digit() {
                            wx = wx.wrapping_mul(10).wrapping_add(u32::from(c - b'0'));
                        } else {
                            break;
                        }
                    }
                    width = i64::from(wx & 0x7fff_ffff);
                    if c != b'.' && c != b'l' {
                        done = true;
                    } else {
                        i -= 1;
                    }
                }
                b'*' => {
                    let w = a.int() as i32;
                    width = i64::from(w);
                    if w < 0 {
                        left_justify = true;
                        width = if w >= -2_147_483_647 {
                            -i64::from(w)
                        } else {
                            0
                        };
                    }
                    let c1 = at(i + 1);
                    if c1 != b'.' && c1 != b'l' {
                        i += 1;
                        c = at(i);
                        done = true;
                    }
                }
                b'.' => {
                    i += 1;
                    c = at(i);
                    if c == b'*' {
                        let p = a.int() as i32;
                        precision = i64::from(p);
                        if p < 0 {
                            precision = if p >= -2_147_483_647 {
                                -i64::from(p)
                            } else {
                                -1
                            };
                        }
                        i += 1;
                        c = at(i);
                    } else {
                        let mut px = 0u32;
                        while c.is_ascii_digit() {
                            px = px.wrapping_mul(10).wrapping_add(u32::from(c - b'0'));
                            i += 1;
                            c = at(i);
                        }
                        precision = i64::from(px & 0x7fff_ffff);
                    }
                    if c == b'l' {
                        i -= 1;
                    } else {
                        done = true;
                    }
                }
                _ => done = true,
            }
            if done {
                break;
            }
            i += 1;
            c = at(i);
            if c == 0 {
                break;
            }
        }
        // `i` is at the conversion character; the next round starts behind it.
        i += 1;
        let (mut xtype, base, signed, upper, alt_prefix) = fmt_info(c);

        // The text of the conversion and its length are produced into `body`; the common
        // tail pads it to `width`.
        let mut body: Vec<u8> = Vec::new();
        match xtype {
            Et::Pointer | Et::Ordinal | Et::Radix | Et::Decimal => {
                if xtype != Et::Decimal {
                    thousand = false;
                }
                let longvalue: u64;
                let prefix: u8;
                if signed {
                    let v = a.int();
                    if v < 0 {
                        longvalue = (!(v as u64)).wrapping_add(1);
                        prefix = b'-';
                    } else {
                        longvalue = v as u64;
                        prefix = flag_prefix;
                    }
                } else {
                    longvalue = a.int() as u64;
                    prefix = 0;
                }
                if longvalue == 0 {
                    alternate = false;
                }
                let has_prefix = i64::from(prefix != 0);
                if zeropad {
                    // (trunk b7abc21) the alternate-form prefix ("0", "0x", "0X") is part of
                    // the width: "width -= (infop->flags>>PREFIXOFST)&3;"
                    if alternate {
                        width -= alt_prefix.len() as i64;
                    }
                    if precision < width - has_prefix {
                        precision = width - has_prefix;
                    }
                }
                if precision >= 37 {
                    // printfTempBuf(): a temporary buffer larger than the limit is refused.
                    let mut need = precision as u64 + 10;
                    if thousand {
                        need += precision as u64 / 3;
                    }
                    // printfTempBuf(): `n>pAccum->nAlloc && n>pAccum->mxAlloc` (printf.c:171).
                    if acc.temp_buf_too_big(need) {
                        return;
                    }
                }
                // Digits, least significant first.
                let mut rev: Vec<u8> = Vec::with_capacity(32);
                if xtype == Et::Ordinal {
                    let mut x = (longvalue % 10) as usize;
                    if x >= 4 || (longvalue / 10) % 10 == 1 {
                        x = 0;
                    }
                    let ord = b"thstndrd";
                    rev.push(ord[x * 2 + 1]);
                    rev.push(ord[x * 2]);
                }
                let cset = if upper { DIGITS_UPPER } else { DIGITS_LOWER };
                let mut lv = longvalue;
                loop {
                    rev.push(cset[(lv % base) as usize]);
                    lv /= base;
                    if lv == 0 {
                        break;
                    }
                }
                while (rev.len() as i64) < precision {
                    rev.push(b'0');
                }
                if thousand {
                    let len = rev.len();
                    let mut with: Vec<u8> = Vec::with_capacity(len + len / 3);
                    for (k, &d) in rev.iter().enumerate() {
                        if k > 0 && k % 3 == 0 {
                            with.push(b',');
                        }
                        with.push(d);
                    }
                    rev = with;
                }
                if prefix != 0 {
                    rev.push(prefix);
                }
                if alternate {
                    for &x in alt_prefix.iter().rev() {
                        rev.push(x);
                    }
                }
                rev.reverse();
                body = rev;
            }
            Et::Float | Et::Exp | Et::Generic => {
                let realvalue = a.double();
                if precision < 0 {
                    precision = 6;
                }
                if precision > 100_000_000 {
                    precision = 100_000_000;
                }
                let i_round: i64 = match xtype {
                    Et::Float => -precision,
                    Et::Generic => {
                        if precision == 0 {
                            precision = 1;
                        }
                        precision
                    }
                    _ => precision + 1,
                };
                let s = fp_decode(realvalue, i_round as i32, if altform2 { 20 } else { 16 });
                let mut digits: &[u8] = s.digits();
                let mut dp = s.dp;
                let mut special_done = false;
                if s.special != 0 {
                    if s.special == 2 {
                        body = if zeropad {
                            b"null".to_vec()
                        } else {
                            b"NaN".to_vec()
                        };
                        special_done = true;
                    } else if zeropad {
                        digits = b"9";
                        dp = 1000;
                    } else {
                        body = if s.negative {
                            b"-Inf".to_vec()
                        } else if flag_prefix != 0 {
                            vec![flag_prefix, b'I', b'n', b'f']
                        } else {
                            b"Inf".to_vec()
                        };
                        special_done = true;
                    }
                }
                if !special_done {
                    let prefix = if s.negative {
                        if alternate
                            && flag_prefix == 0
                            && xtype == Et::Float
                            && i64::from(dp) <= i_round
                        {
                            0
                        } else {
                            b'-'
                        }
                    } else {
                        flag_prefix
                    };
                    let mut exp = dp - 1;
                    let flag_rtz;
                    if xtype == Et::Generic {
                        precision -= 1;
                        flag_rtz = !alternate;
                        if exp < -4 || i64::from(exp) > precision {
                            xtype = Et::Exp;
                        } else {
                            precision -= i64::from(exp);
                            xtype = Et::Float;
                        }
                    } else {
                        flag_rtz = altform2;
                    }
                    let mut e2: i64 = if xtype == Et::Exp {
                        0
                    } else {
                        i64::from(dp) - 1
                    };
                    let mut need = e2.max(0) + precision + width + 10;
                    if thousand && e2 > 0 {
                        need += (e2 + 2) / 3;
                    }
                    // printf.c:667-684 & 788-800 (trunk 18732db): when mxAlloc==0 (fixed-size
                    // buffer such as sqlite3_snprintf), render into temporary `z` and let
                    // `acc.append(&z)` copy as much of the actual rendered output as fits;
                    // otherwise enlarge upfront and drop the conversion on error.
                    {
                        let need_u = usize::try_from(need).unwrap_or(usize::MAX);
                        if acc.n_char().saturating_add(need_u) >= acc.n_alloc
                            && !(acc.mx_alloc == 0 && acc.acc_error == 0)
                            && acc.enlarge(need_u) < need_u
                        {
                            continue 'outer;
                        }
                    }
                    let mut z: Vec<u8> =
                        Vec::with_capacity(usize::try_from(need.min(4096)).unwrap_or(64));
                    let flag_dp = precision > 0 || alternate || altform2;
                    if prefix != 0 {
                        z.push(prefix);
                    }
                    let sn = digits.len() as i64;
                    let mut j: i64 = 0;
                    if e2 < 0 {
                        z.push(b'0');
                    } else if thousand {
                        while e2 >= 0 {
                            if j < sn {
                                z.push(digits[j as usize]);
                                j += 1;
                            } else {
                                z.push(b'0');
                            }
                            if e2 % 3 == 0 && e2 > 1 {
                                z.push(b',');
                            }
                            e2 -= 1;
                        }
                    } else {
                        j = (e2 + 1).min(sn);
                        z.extend_from_slice(&digits[..j as usize]);
                        e2 -= j;
                        if e2 >= 0 {
                            z.resize(z.len() + (e2 + 1) as usize, b'0');
                            e2 = -1;
                        }
                    }
                    if flag_dp {
                        z.push(b'.');
                    }
                    if e2 < -1 && precision > 0 {
                        let nn = (-1 - e2).min(precision);
                        z.resize(z.len() + nn as usize, b'0');
                        precision -= nn;
                    }
                    if precision > 0 {
                        let nn = (sn - j).min(precision);
                        if nn > 0 {
                            z.extend_from_slice(&digits[j as usize..(j + nn) as usize]);
                            precision -= nn;
                        }
                        if precision > 0 && !flag_rtz {
                            z.resize(z.len() + precision as usize, b'0');
                        }
                    }
                    if flag_rtz && flag_dp {
                        while z.last() == Some(&b'0') {
                            z.pop();
                        }
                        if z.last() == Some(&b'.') {
                            if altform2 {
                                z.push(b'0');
                            } else {
                                z.pop();
                            }
                        }
                    }
                    if xtype == Et::Exp {
                        exp = dp - 1;
                        z.push(if upper { b'E' } else { b'e' });
                        if exp < 0 {
                            z.push(b'-');
                            exp = -exp;
                        } else {
                            z.push(b'+');
                        }
                        if exp >= 100 {
                            z.push(b'0' + (exp / 100) as u8);
                            exp %= 100;
                        }
                        z.push(b'0' + (exp / 10) as u8);
                        z.push(b'0' + (exp % 10) as u8);
                    }
                    let length = z.len() as i64;
                    if length < width {
                        let n_pad = (width - length) as usize;
                        if left_justify {
                            z.resize(z.len() + n_pad, b' ');
                        } else if !zeropad {
                            let mut p = vec![b' '; n_pad];
                            p.extend_from_slice(&z);
                            z = p;
                        } else {
                            let adj = usize::from(prefix != 0);
                            let mut p = Vec::with_capacity(z.len() + n_pad);
                            p.extend_from_slice(&z[..adj]);
                            p.resize(adj + n_pad, b'0');
                            p.extend_from_slice(&z[adj..]);
                            z = p;
                        }
                    }
                    acc.append(&z);
                    continue 'outer;
                }
            }
            Et::Size => {
                width = 0;
            }
            Et::Percent => {
                body.push(b'%');
            }
            Et::CharX => {
                let t = a.text();
                let mut buf: Vec<u8> = Vec::with_capacity(4);
                match t.as_deref() {
                    Some(z) if !z.is_empty() => {
                        buf.push(z[0]);
                        if z[0] & 0xc0 == 0xc0 {
                            let mut k = 1;
                            while buf.len() < 4 && k < z.len() && z[k] & 0xc0 == 0x80 {
                                buf.push(z[k]);
                                k += 1;
                            }
                        }
                    }
                    // NULL and the empty string both give the terminator byte itself.
                    _ => buf.push(0),
                }
                if precision > 1 {
                    // printf.c:723-750
                    let mut n_prior: i64 = 1;
                    width -= precision - 1;
                    if width > 1 && !left_justify {
                        acc.append_char(width - 1, b' ');
                        width = 0;
                    }
                    acc.append(&buf);
                    precision -= 1;
                    while precision > 1 {
                        if n_prior > precision - 1 {
                            n_prior = precision - 1;
                        }
                        let n_copy = usize::try_from((buf.len() as i64).saturating_mul(n_prior)).unwrap_or(usize::MAX);
                        if acc.n_char().saturating_add(n_copy) >= acc.n_alloc {
                            acc.enlarge(n_copy);
                        }
                        if acc.acc_error != 0 {
                            break;
                        }
                        let len = acc.z_text.len();
                        acc.z_text.extend_from_within(len - n_copy..len);
                        precision -= n_prior;
                        n_prior *= 2;
                    }
                }
                adjust_width_for_utf8(true, &mut width, &buf);
                body = buf;
            }
            Et::Token => {
                // printf.c:1088-1108: `%T` appends `pToken->n` bytes, `%#T` `pExpr->u.zToken`
                // (`sqlite3_str_appendall`); only with SQLITE_PRINTF_INTERNAL, else the rendering ends.
                if acc.printf_flags & SQLITE_PRINTF_INTERNAL == 0 {
                    return;
                }
                let raw = a.raw();
                if let Some(z) = raw.as_deref() {
                    if alternate {
                        let z = z.iter().position(|&c| c == 0).map_or(z, |p| &z[..p]);
                        acc.append(z);
                    } else if !z.is_empty() {
                        acc.append(z);
                    }
                }
                continue 'outer;
            }
            Et::Str | Et::DynStr => {
                let t = a.text();
                let z: &[u8] = t.as_deref().unwrap_or(b"");
                if xtype == Et::DynStr && t.is_some() && acc.n_char() == 0 && acc.mx_alloc != 0 && width == 0 && precision < 0 && acc.acc_error == 0 {
                    // printf.c:868-877: `%z` as the first conversion reuses the argument's allocation;
                    // `nAlloc = sqlite3DbMallocSize(bufpt)`: here the size of the text's block (the
                    // allocator-dependent point, see `StrAccum`).
                    acc.z_text = z.to_vec();
                    acc.n_alloc = z.len() + 1;
                    continue 'outer;
                }
                let length = if precision >= 0 {
                    if altform2 {
                        let mut p = 0usize;
                        let mut left = precision;
                        while left > 0 && p < z.len() {
                            left -= 1;
                            let b = z[p];
                            p += 1;
                            if b >= 0xc0 {
                                while p < z.len() && z[p] & 0xc0 == 0x80 {
                                    p += 1;
                                }
                            }
                        }
                        p
                    } else {
                        z.len()
                            .min(usize::try_from(precision).unwrap_or(usize::MAX))
                    }
                } else {
                    z.len()
                };
                adjust_width_for_utf8(altform2, &mut width, &z[..length]);
                // printf.c:1146-1160 (the common tail): the padding and `sqlite3_str_append(pAccum, bufpt, length)`
                // straight from the argument, no intermediate copy
                let pad = width - length as i64;
                if pad > 0 && !left_justify {
                    acc.append_char(pad, b' ');
                }
                acc.append(&z[..length]);
                if pad > 0 && left_justify {
                    acc.append_char(pad, b' ');
                }
                continue 'outer;
            }
            Et::EscJ | Et::EscBigJ => {
                let t = a.text();
                let i_start = acc.z_text.len();
                match t.as_deref() {
                    None => {
                        if xtype == Et::EscBigJ {
                            acc.append(b"null");
                        }
                    }
                    Some(esc) => {
                        if xtype == Et::EscBigJ {
                            acc.append(b"\"");
                        }
                        let eat = |k: usize| -> u8 { if k < esc.len() { esc[k] } else { 0 } };
                        let mut px: i64 = precision;
                        if px < 0 {
                            px = 0x7fff_ffff;
                        } else if altform2 {
                            let mut k = 0i64;
                            while k < px && eat(k as usize) != 0 {
                                if eat(k as usize) & 0xc0 == 0x80 {
                                    px += 1;
                                }
                                k += 1;
                            }
                            if k == px {
                                while eat(px as usize) & 0xc0 == 0x80 {
                                    px += 1;
                                }
                            }
                        }
                        let mut j = 0usize;
                        let mut k = 0usize;
                        while (k as i64) < px {
                            let ch = eat(k);
                            if ch <= 0x1f || ch == b'"' || ch == b'\\' {
                                if j < k {
                                    acc.append(&esc[j..k]);
                                }
                                j = k + 1;
                                if ch == 0 {
                                    break;
                                }
                                acc.append(b"\\");
                                if ch > 0x1f {
                                    acc.append(&[ch]);
                                } else if (1u32 << ch) & 0x3700 != 0 {
                                    acc.append(&[b"btn?fr"[(ch - 8) as usize]]);
                                } else {
                                    acc.append(b"u00");
                                    acc.append(&[DIGITS_LOWER[(ch >> 4) as usize]]);
                                    acc.append(&[DIGITS_LOWER[(ch & 0xf) as usize]]);
                                }
                            }
                            k += 1;
                        }
                        if j < k && j < esc.len() {
                            acc.append(&esc[j..k.min(esc.len())]);
                        }
                        if xtype == Et::EscBigJ {
                            acc.append(b"\"");
                        }
                    }
                }
                if width > 0 && acc.acc_error == 0 {
                    let nn = (acc.z_text.len() - i_start) as i64;
                    let mut len = nn;
                    if altform2 && nn > 0 {
                        for &b in &acc.z_text[i_start..] {
                            if b & 0xc0 == 0x80 {
                                len -= 1;
                            }
                        }
                    }
                    if width > len {
                        let sp = width - len;
                        // printf.c:962-976: append `sp` spaces, then move the text behind them
                        acc.append_char(sp, b' ');
                        if !left_justify && nn > 0 && acc.acc_error == 0 {
                            acc.z_text[i_start..].rotate_right(sp as usize);
                        }
                    }
                }
                continue 'outer;
            }
            Et::EscQ | Et::EscBigQ | Et::EscW => {
                let t = a.text();
                let mut need_quote = 0u8;
                let esc: &[u8] = match t.as_deref() {
                    None => {
                        if xtype == Et::EscBigQ {
                            b"NULL"
                        } else {
                            b"(NULL)"
                        }
                    }
                    Some(z) => {
                        if xtype == Et::EscBigQ {
                            need_quote = 1;
                        }
                        z
                    }
                };
                let q = if xtype == Et::EscW {
                    alternate = false;
                    b'"'
                } else {
                    b'\''
                };
                // Number of input bytes used: `precision` bytes (characters with `!`).
                let mut k = precision;
                let mut used = 0usize;
                while k != 0 && used < esc.len() {
                    let ch = esc[used];
                    if altform2 && ch & 0xc0 == 0xc0 {
                        while used + 1 < esc.len() && esc[used + 1] & 0xc0 == 0x80 {
                            used += 1;
                        }
                    }
                    used += 1;
                    k -= 1;
                }
                if alternate {
                    let n_ctrl = esc[..used].iter().filter(|&&b| b <= 0x1f).count();
                    if n_ctrl > 0 || xtype == Et::EscQ {
                        if xtype == Et::EscBigQ {
                            need_quote = 2;
                        }
                    } else {
                        alternate = false;
                    }
                }
                // printf.c:1020-1045: the size of the temporary buffer is checked (printfTempBuf)
                {
                    let mut n = esc[..used].iter().filter(|&&b| b == q).count() as u64;
                    if alternate {
                        let n_back = esc[..used].iter().filter(|&&b| b == b'\\').count() as u64;
                        let n_ctrl = esc[..used].iter().filter(|&&b| b != b'\\' && b <= 0x1f).count() as u64;
                        if n_ctrl > 0 || xtype == Et::EscQ {
                            n += n_back + 5 * n_ctrl;
                            if xtype == Et::EscBigQ {
                                n += 10;
                            }
                        }
                    }
                    n += used as u64 + 3;
                    if n > 70 && acc.temp_buf_too_big(n) {
                        return;
                    }
                }
                let z = escape_sql_bytes(&esc[..used], q, need_quote, alternate);
                adjust_width_for_utf8(altform2, &mut width, &z);
                body = z;
            }
            Et::Invalid => break 'outer,
        }
        let pad = width - body.len() as i64;
        if pad > 0 {
            if !left_justify {
                acc.append_char(pad, b' ');
            }
            acc.append(&body);
            if left_justify {
                acc.append_char(pad, b' ');
            }
        } else {
            acc.append(&body);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::sqlite_printf;
    use sqliters_types::Value;

    fn p(fmt: &str, args: &[Value]) -> String {
        String::from_utf8_lossy(&sqlite_printf(fmt.as_bytes(), args).unwrap()).into_owned()
    }

    // Expected strings are the output of C SQLite 3.54.1 `SELECT printf(...)`.
    #[test]
    fn printf_matches_c() {
        let r = |x: f64| Value::Real(x);
        let i = |x: i64| Value::Integer(x);
        let t = |x: &str| Value::Text(x.to_owned());
        assert_eq!(
            p(
                "%d|%5d|%-5d|%05d|%+d|%,d",
                &[i(42), i(42), i(42), i(42), i(42), i(1234567)]
            ),
            "42|   42|42   |00042|+42|1,234,567"
        );
        assert_eq!(
            p(
                "%x|%X|%#x|%o|%#o|%u",
                &[i(255), i(255), i(255), i(8), i(8), i(-1)]
            ),
            "ff|FF|0xff|10|010|18446744073709551615"
        );
        assert_eq!(
            p(
                "%f|%.2f|%10.3f|%-10.1f|%e|%g",
                &[
                    r(1.5),
                    r(2.345),
                    r(7.38951),
                    r(2.25),
                    r(12345.678),
                    r(0.0001)
                ]
            ),
            "1.500000|2.35|     7.390|2.3       |1.234568e+04|0.0001"
        );
        assert_eq!(
            p(
                "%g|%g|%G|%!g|%#g",
                &[r(1e20), r(123456789.0), r(1e-10), r(2.0), r(2.0)]
            ),
            "1e+20|1.23457e+08|1E-10|2.0|2.00000"
        );
        assert_eq!(
            p("%.17g|%!.17g|%.20e", &[r(0.1), r(0.1), r(0.1)]),
            "0.1|0.1|1.00000000000000000000e-01"
        );
        assert_eq!(
            p(
                "%s|%5s|%-5s|%.2s|%q|%Q|%w",
                &[
                    t("ab"),
                    t("ab"),
                    t("ab"),
                    t("abc"),
                    t("it's"),
                    t("it's"),
                    t("a\"b")
                ]
            ),
            "ab|   ab|ab   |ab|it''s|'it''s'|a\"\"b"
        );
        assert_eq!(
            p(
                "%Q|%q|%s|%d",
                &[Value::Null, Value::Null, Value::Null, Value::Null]
            ),
            "NULL|(NULL)||0"
        );
        assert_eq!(
            p(
                "%c|%3c|%r|%r|%r|%r",
                &[t("xyz"), t("a"), i(1), i(2), i(3), i(11)]
            ),
            "x|  a|1st|2nd|3rd|11th"
        );
        assert_eq!(p("%5%|%y|after", &[]), "    %|");
        assert_eq!(
            p("%f|%010.2f|%+.0f", &[r(f64::INFINITY), r(-1.5), r(2.5)]),
            "Inf|-000001.50|+3"
        );
        assert_eq!(
            p("%!0.17g|%!0.17g", &[r(f64::INFINITY), r(f64::NEG_INFINITY)]),
            "9.0e+999|-9.0e+999"
        );
        assert_eq!(
            p("%,d|%,d|%,.2f", &[i(-1234), i(999), r(1234567.891)]),
            "-1,234|999|1,234,567.89"
        );
    }
}
