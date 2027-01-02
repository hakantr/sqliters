//! `csv` and `csv_wr` virtual table modules: a read-only view of CSV text (`ext/misc/csv.c`,
//! compiled with `SQLITE_TEST` as testfixture links it, so `testflags=N` and `csv_wr` exist).
#![forbid(unsafe_code)]

use sqliters_types::{
    ErrorCode, Result, SqliteError, VTabConfigOption, VTabConstraintOp, VTabHostContext,
    VTabIndexInfo, VTabUpdateOperation, Value, VirtualCursor, VirtualTable, VirtualTableModule,
};

/// `EOF` of `<stdio.h>`.
const EOF: i32 = -1;

/// `CSV_MXERR`: the longest error message of a [`CsvReader`].
const CSV_MXERR: usize = 200;

/// `CSVTEST_FIDX`: pretend that a constrained search costs less.
const CSVTEST_FIDX: u32 = 0x0001;

/// `SQLITE_MAX_COLUMN` (the value `sqlite3_limit(db, SQLITE_LIMIT_COLUMN, -1)` starts with).
const MAX_COLUMN: i64 = 2000;

/// `struct CsvReader`: reads CSV text from memory (`csv_reader_open()` slurps a file whole, so
/// the C input buffer and `ftell()` bookkeeping reduce to one offset).
struct CsvReader {
    /// The input text; `None` before [`Self::open`] and after [`Self::reset`] (`p->in==0` and
    /// `p->zIn==0`).
    input: Option<Vec<u8>>,
    /// `p->iIn`: the next unread byte of `input`.
    i_in: usize,
    /// `p->z[0..n]`: the accumulated text of a field. `z_alloc` is whether `p->z!=0`.
    z: Vec<u8>,
    z_alloc: bool,
    /// `p->nLine`
    n_line: i64,
    /// `p->bNotFirst`
    b_not_first: bool,
    /// `p->cTerm`: the character that terminated the most recent field
    c_term: i32,
    /// `p->zErr`
    err: String,
}

impl CsvReader {
    /// `csv_reader_init()`
    fn new() -> Self {
        Self {
            input: None,
            i_in: 0,
            z: Vec::new(),
            z_alloc: false,
            n_line: 0,
            b_not_first: false,
            c_term: 0,
            err: String::new(),
        }
    }

    /// `csv_reader_reset()`
    fn reset(&mut self) {
        *self = Self::new();
    }

    /// `csv_errmsg()`: `sqlite3_vsnprintf(CSV_MXERR, ...)` keeps at most CSV_MXERR-1 bytes.
    fn errmsg(&mut self, msg: String) {
        let mut end = msg.len().min(CSV_MXERR - 1);
        while !msg.is_char_boundary(end) {
            end -= 1;
        }
        self.err = msg[..end].to_owned();
    }

    /// `csv_reader_open()`: returns whether it failed (the error is in `self.err`).
    fn open(&mut self, filename: Option<&str>, path: Option<&std::path::Path>, data: Option<&str>) -> bool {
        if let (Some(name), Some(path)) = (filename, path) {
            // (fopen() resolves a relative name against the working directory; the host
            // resolves it, see VTabHostContext::resolve_path)
            match std::fs::read(path) {
                Ok(bytes) => self.input = Some(bytes),
                Err(_) => {
                    self.reset();
                    self.errmsg(format!("cannot open '{name}' for reading"));
                    return true;
                }
            }
        } else {
            // (zData is a C string: the text ends at its first NUL)
            let data = data.unwrap_or_default().as_bytes();
            let end = data.iter().position(|&b| b == 0).unwrap_or(data.len());
            self.input = Some(data[..end].to_vec());
        }
        false
    }

    /// `csv_getc()`
    fn getc(&mut self) -> i32 {
        match &self.input {
            Some(input) if self.i_in < input.len() => {
                let c = i32::from(input[self.i_in]);
                self.i_in += 1;
                c
            }
            _ => EOF,
        }
    }

    /// `csv_append()`
    fn append(&mut self, c: i32) {
        self.z_alloc = true;
        self.z.push(c as u8);
    }

    /// `csv_read_one_field()`: reads one field of CSV text (rfc4180, with `,` as the only
    /// separator) into `self.z`. Returns whether `p->z` is non-NULL: false at end of input.
    fn read_one_field(&mut self) -> bool {
        loop {
            self.z.clear();
            let mut c = self.getc();
            if c == EOF {
                self.c_term = EOF;
                return false;
            }
            if c == i32::from(b'"') {
                let (mut pc, mut ppc) = (0i32, 0i32);
                let start_line = self.n_line;
                loop {
                    c = self.getc();
                    if c <= i32::from(b'"') || pc == i32::from(b'"') {
                        if c == i32::from(b'\n') {
                            self.n_line += 1;
                        }
                        if c == i32::from(b'"') && pc == i32::from(b'"') {
                            pc = 0;
                            continue;
                        }
                        if (c == i32::from(b',') && pc == i32::from(b'"'))
                            || (c == i32::from(b'\n') && pc == i32::from(b'"'))
                            || (c == i32::from(b'\n') && pc == i32::from(b'\r') && ppc == i32::from(b'"'))
                            || (c == EOF && pc == i32::from(b'"'))
                        {
                            // do{ p->n--; }while( p->z[p->n]!='"' );
                            while let Some(last) = self.z.pop() {
                                if last == b'"' {
                                    break;
                                }
                            }
                            self.c_term = c as i8 as i32;
                            break;
                        }
                        if pc == i32::from(b'"') && c != i32::from(b'\r') {
                            self.errmsg(format!("line {}: unescaped \" character", self.n_line + 1));
                            break;
                        }
                        if c == EOF {
                            self.errmsg(format!(
                                "line {}: unterminated \"-quoted field",
                                start_line + 1
                            ));
                            self.c_term = c as i8 as i32;
                            break;
                        }
                    }
                    self.append(c);
                    ppc = pc;
                    pc = c;
                }
            } else {
                // If this is the first field being parsed and it begins with the UTF-8 BOM
                // (0xEF BB BF) then skip the BOM
                if (c & 0xff) == 0xef && !self.b_not_first {
                    self.append(c);
                    c = self.getc();
                    if (c & 0xff) == 0xbb {
                        self.append(c);
                        c = self.getc();
                        if (c & 0xff) == 0xbf {
                            self.b_not_first = true;
                            self.z.clear();
                            continue; // return csv_read_one_field(p);
                        }
                    }
                }
                while c > i32::from(b',')
                    || (c != EOF && c != i32::from(b',') && c != i32::from(b'\n'))
                {
                    self.append(c);
                    c = self.getc();
                }
                if c == i32::from(b'\n') {
                    self.n_line += 1;
                    if self.z.last() == Some(&b'\r') {
                        self.z.pop();
                    }
                }
                self.c_term = c as i8 as i32;
            }
            self.b_not_first = true;
            return self.z_alloc;
        }
    }
}

/// `csv_skip_whitespace()`: `isspace()` in the "C" locale.
fn skip_whitespace(z: &str) -> &str {
    z.trim_start_matches(|c: char| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c'))
}

/// `csv_trim_whitespace()`: the loop tests `z[n]` (the terminator first), so it removes the
/// whitespace at the end of the string.
fn trim_whitespace(z: &str) -> &str {
    z.trim_end_matches(|c: char| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c'))
}

/// `csv_dequote()`
fn dequote(z: &str) -> String {
    let bytes = z.as_bytes();
    let quote = bytes.first().copied().unwrap_or(0);
    if (quote != b'\'' && quote != b'"') || bytes.len() < 2 || bytes[bytes.len() - 1] != quote {
        return z.to_owned();
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 1;
    while i < bytes.len() - 1 {
        if bytes[i] == quote && bytes.get(i + 1) == Some(&quote) {
            i += 1;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `csv_parameter()`: "TAG = VALUE"; the value part, or `None`.
fn parameter<'a>(tag: &str, z: &'a str) -> Option<&'a str> {
    let z = skip_whitespace(z);
    let z = z.strip_prefix(tag)?;
    let z = skip_whitespace(z).strip_prefix('=')?;
    Some(skip_whitespace(z))
}

/// `csv_string_parameter()`: whether the parameter is seen (even when it is an error, which is
/// left in `rdr.err`).
fn string_parameter(rdr: &mut CsvReader, name: &str, arg: &str, value: &mut Option<String>) -> bool {
    let Some(raw) = parameter(name, arg) else { return false };
    rdr.err.clear();
    if value.is_some() {
        rdr.errmsg(format!("more than one '{name}' parameter"));
        return true;
    }
    *value = Some(dequote(trim_whitespace(raw)));
    true
}

/// `csv_boolean()`: -1 when it cannot be told.
fn boolean(z: &str) -> i32 {
    let ci = |w: &str| z.eq_ignore_ascii_case(w);
    if ci("yes") || ci("on") || ci("true") || z == "1" {
        1
    } else if ci("no") || ci("off") || ci("false") || z == "0" {
        0
    } else {
        -1
    }
}

/// `csv_boolean_parameter()`: "TAG = BOOLEAN" or just "TAG".
fn boolean_parameter(tag: &str, z: &str) -> Option<i32> {
    let z = skip_whitespace(z).strip_prefix(tag)?;
    let z = skip_whitespace(z);
    if z.is_empty() {
        return Some(1);
    }
    let z = skip_whitespace(z.strip_prefix('=')?);
    let b = boolean(z);
    (b >= 0).then_some(b)
}

/// `atoi()` of the text after optional whitespace and sign.
fn atoi(z: &str) -> i32 {
    let z = z.trim_start_matches(|c: char| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c'));
    let (neg, digits) = match z.as_bytes().first() {
        Some(b'-') => (true, &z[1..]),
        Some(b'+') => (false, &z[1..]),
        _ => (false, z),
    };
    let mut n: i64 = 0;
    for b in digits.bytes().take_while(u8::is_ascii_digit) {
        n = (n * 10 + i64::from(b - b'0')).min(i64::from(i32::MAX) + 1);
    }
    (if neg { -n } else { n }).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// The two modules: `csv` (no xUpdate) and `csv_wr` (an xUpdate that always answers
/// SQLITE_READONLY, `CsvModuleFauxWrite`).
pub struct CsvModule {
    writable: bool,
}

impl CsvModule {
    /// The `csv` module.
    pub const fn new() -> Self {
        Self { writable: false }
    }

    /// The `csv_wr` module.
    pub const fn faux_write() -> Self {
        Self { writable: true }
    }

    /// `csvtabConnect()`
    fn connect_impl(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        let mut b_header = -1i32;
        let mut tst_flags = 0u32;
        let mut n_col = -99i64;
        let mut rdr = CsvReader::new();
        let (mut filename, mut data, mut schema) = (None, None, None);
        let fail = |rdr: &CsvReader| Err(SqliteError::new(ErrorCode::Error, rdr.err.clone()));
        for z in args {
            let z = z.as_str();
            if string_parameter(&mut rdr, "filename", z, &mut filename)
                || string_parameter(&mut rdr, "data", z, &mut data)
                || string_parameter(&mut rdr, "schema", z, &mut schema)
            {
                if !rdr.err.is_empty() {
                    return fail(&rdr);
                }
            } else if let Some(b) = boolean_parameter("header", z) {
                if b_header >= 0 {
                    rdr.errmsg("more than one 'header' parameter".to_owned());
                    return fail(&rdr);
                }
                b_header = b;
            } else if let Some(v) = parameter("testflags", z) {
                tst_flags = atoi(v) as u32;
            } else if let Some(v) = parameter("columns", z) {
                if n_col > 0 {
                    rdr.errmsg("more than one 'columns' parameter".to_owned());
                    return fail(&rdr);
                }
                n_col = i64::from(atoi(v));
                if n_col <= 0 {
                    rdr.errmsg("column= value must be positive".to_owned());
                    return fail(&rdr);
                } else if n_col > MAX_COLUMN {
                    rdr.errmsg(format!("column= value too big, max {MAX_COLUMN}"));
                    return fail(&rdr);
                }
            } else {
                rdr.errmsg(format!("bad parameter: '{z}'"));
                return fail(&rdr);
            }
        }
        if filename.is_none() == data.is_none() {
            rdr.errmsg("must specify either filename= or data= but not both".to_owned());
            return fail(&rdr);
        }
        let path = filename.as_deref().map(|f| ctx.resolve_path(std::path::Path::new(f)));
        if (n_col <= 0 || b_header == 1) && rdr.open(filename.as_deref(), path.as_deref(), data.as_deref()) {
            return fail(&rdr);
        }
        let mut tab_cols = 0i64;
        let schema = match schema {
            Some(schema) => {
                if n_col < 0 {
                    loop {
                        rdr.read_one_field();
                        tab_cols += 1;
                        if rdr.c_term != i32::from(b',') {
                            break;
                        }
                    }
                } else {
                    tab_cols = n_col;
                    if b_header == 1 {
                        // csv.c:627 (trunk 49c7714): skip the header when schema= and columns=
                        // are both specified.
                        loop {
                            rdr.read_one_field();
                            if rdr.c_term != i32::from(b',') {
                                break;
                            }
                        }
                    }
                }
                schema
            }
            None => {
                let mut s = String::from("CREATE TABLE x(");
                let mut sep = "";
                let mut i_col = 0i64;
                if n_col < 0 && b_header < 1 {
                    n_col = 0;
                    loop {
                        rdr.read_one_field();
                        n_col += 1;
                        if rdr.c_term != i32::from(b',') {
                            break;
                        }
                    }
                }
                if n_col > 0 && b_header < 1 {
                    for i in 0..n_col {
                        s.push_str(&format!("{sep}c{i} TEXT"));
                        sep = ",";
                    }
                } else {
                    loop {
                        let have = rdr.read_one_field();
                        if (n_col > 0 && i_col < n_col) || (n_col < 0 && b_header != 0) {
                            // "%w" of a NULL argument is "(NULL)"
                            let name = if have {
                                String::from_utf8_lossy(&rdr.z).into_owned()
                            } else {
                                "(NULL)".to_owned()
                            };
                            let name = name.split('\0').next().unwrap_or_default().replace('"', "\"\"");
                            s.push_str(&format!("{sep}\"{name}\" TEXT"));
                            sep = ",";
                            i_col += 1;
                        }
                        if rdr.c_term != i32::from(b',') {
                            break;
                        }
                    }
                    if n_col < 0 {
                        n_col = i_col;
                    } else {
                        while i_col < n_col {
                            i_col += 1;
                            s.push_str(&format!("{sep}c{i_col} TEXT"));
                            sep = ",";
                        }
                    }
                }
                tab_cols = n_col;
                s.push(')');
                s
            }
        };
        if !rdr.err.is_empty() {
            return fail(&rdr);
        }
        let i_start = if b_header != 1 { 0 } else { rdr.i_in };
        let n_line_start = if b_header == 1 { rdr.n_line } else { 0 };
        rdr.reset();
        if let Err(e) = ctx.declare_vtab(&schema) {
            // (sqlite3_errmsg(db) after a declare failure that has no message of its own)
            let reason = if e.message.is_empty() { "not an error" } else { e.message.as_str() };
            rdr.errmsg(format!("bad schema: '{schema}' - {reason}"));
            return fail(&rdr);
        }
        // Rationale for DIRECTONLY (csv.c): an attacker who controls a database schema could
        // use this vtab to exfiltrate sensitive data from other files in the filesystem.
        ctx.set_vtab_config(VTabConfigOption::DirectOnly)?;
        Ok(Box::new(CsvTable {
            path,
            filename,
            data,
            i_start,
            n_line_start,
            n_col: tab_cols.max(0) as usize,
            tst_flags,
            writable: self.writable,
        }))
    }
}

impl Default for CsvModule {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtualTableModule for CsvModule {
    fn name(&self) -> &str {
        if self.writable { "csv_wr" } else { "csv" }
    }

    fn is_read_only(&self) -> bool {
        !self.writable
    }

    fn create(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        self.connect_impl(ctx, args)
    }

    fn connect(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        self.connect_impl(ctx, args)
    }
}

/// `struct CsvTable`
struct CsvTable {
    filename: Option<String>,
    /// `filename` as resolved by the host
    path: Option<std::path::PathBuf>,
    data: Option<String>,
    /// `iStart`: the offset of the data after the header line
    i_start: usize,
    /// `nLineStart`: number of lines before `iStart` (`csv.c:322`, trunk `5102cbb`)
    n_line_start: i64,
    n_col: usize,
    tst_flags: u32,
    writable: bool,
}

impl VirtualTable for CsvTable {
    /// `csvtabBestIndex()`: only a full table scan; with `testflags=1` an artificial plan
    /// takes every usable `==`, LIKE and GLOB constraint at a cost of 10 without omitting any.
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        info.estimated_cost = 1_000_000.0;
        if self.tst_flags & CSVTEST_FIDX != 0 {
            let mut n_const = 0;
            for (i, c) in info.constraints.iter().enumerate() {
                if !c.usable {
                    continue;
                }
                if matches!(c.op, VTabConstraintOp::Eq | VTabConstraintOp::Like | VTabConstraintOp::Glob) {
                    info.estimated_cost = 10.0;
                    info.constraint_usage[n_const].argv_index = n_const + 1;
                    n_const += 1;
                    let _ = i;
                }
            }
        }
        Ok(())
    }

    /// `csvtabOpen()`
    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        let mut rdr = CsvReader::new();
        if rdr.open(self.filename.as_deref(), self.path.as_deref(), self.data.as_deref()) {
            return Err(SqliteError::new(ErrorCode::Error, rdr.err));
        }
        Ok(Box::new(CsvCursor {
            rdr,
            i_start: self.i_start,
            n_line_start: self.n_line_start,
            n_col: self.n_col,
            az_val: vec![None; self.n_col],
            i_rowid: 0,
        }))
    }

    fn update(&mut self, _ctx: &mut dyn VTabHostContext, _op: VTabUpdateOperation) -> Result<Option<i64>> {
        debug_assert!(self.writable);
        // csvtabUpdate(): SQLITE_READONLY
        Err(SqliteError::new(ErrorCode::ReadOnly, ErrorCode::ReadOnly.as_str()))
    }
}

/// `struct CsvCursor`
struct CsvCursor {
    rdr: CsvReader,
    i_start: usize,
    n_line_start: i64,
    n_col: usize,
    /// `azVal`: the value of the current row
    az_val: Vec<Option<Vec<u8>>>,
    /// `iRowid`: negative at end of input
    i_rowid: i64,
}

impl CsvCursor {
    /// `csvtabNext()`
    fn advance(&mut self) -> Result<()> {
        let mut i = 0;
        let mut have;
        loop {
            have = self.rdr.read_one_field();
            if !have {
                break;
            }
            if i < self.n_col {
                self.az_val[i] = Some(self.rdr.z.clone());
                i += 1;
            }
            if self.rdr.c_term != i32::from(b',') {
                break;
            }
        }
        // csv.c:770 (trunk 5102cbb): report malformed quoted fields and OOMs as errors.
        if !self.rdr.err.is_empty() {
            return Err(SqliteError::new(ErrorCode::Error, self.rdr.err.clone()));
        }
        if !have && i == 0 {
            self.i_rowid = -1;
        } else {
            self.i_rowid += 1;
            // csv.c:767 (trunk 3698270): input ending with ',' yields an empty string for that
            // trailing field, while missing columns are NULL-filled.
            if !have && i < self.n_col {
                self.az_val[i] = Some(Vec::new());
                i += 1;
            }
            while i < self.n_col {
                self.az_val[i] = None;
                i += 1;
            }
        }
        Ok(())
    }
}

impl VirtualCursor for CsvCursor {
    /// `csvtabFilter()`: rewinds to the start of the data.
    fn filter(
        &mut self,
        _ctx: &mut dyn VTabHostContext,
        _idx_num: i32,
        _idx_str: Option<&str>,
        _args: &[Value],
    ) -> Result<()> {
        self.i_rowid = 0;
        self.rdr.n_line = self.n_line_start;
        // csv.c:844 (trunk f940917): skip UTF-8 BOM on every scan when starting at offset 0.
        self.rdr.b_not_first = self.i_start > 0;
        self.rdr.err.clear();
        // (csv_append(&pCur->rdr, 0): the field buffer is always allocated)
        self.rdr.z_alloc = true;
        self.rdr.i_in = self.i_start;
        self.advance()
    }

    fn next(&mut self) -> Result<()> {
        self.advance()
    }

    fn eof(&self) -> bool {
        self.i_rowid < 0
    }

    /// `csvtabColumn()`: `sqlite3_result_text(.., -1, ..)`: the text up to the first NUL.
    fn column(&self, col_idx: usize) -> Result<Value> {
        match self.az_val.get(col_idx) {
            Some(Some(bytes)) => {
                let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
                Ok(Value::Text(String::from_utf8_lossy(&bytes[..end]).into_owned()))
            }
            _ => Ok(Value::Null),
        }
    }

    fn column_raw_text(&self, col_idx: usize) -> Option<Vec<u8>> {
        let bytes = self.az_val.get(col_idx)?.as_ref()?;
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        std::str::from_utf8(&bytes[..end]).is_err().then(|| bytes[..end].to_vec())
    }

    fn rowid(&self) -> Result<i64> {
        Ok(self.i_rowid)
    }
}
