//! `prefixes` virtual table and `prefix_length()` function (`ext/misc/prefixes.c`).
#![forbid(unsafe_code)]

use sqliters_types::{
    ErrorCode, Result, SqliteError, VTabConfigOption, VTabConstraintOp, VTabHostContext,
    VTabIndexInfo, Value, VirtualCursor, VirtualTable, VirtualTableModule,
};

/// The `prefixes` module: `SELECT prefix FROM prefixes('abcdefg')`, every prefix of the string
/// from the longest to the empty one.
pub struct PrefixesModule;

impl VirtualTableModule for PrefixesModule {
    fn name(&self) -> &str {
        "prefixes"
    }

    // (xCreate is 0: eponymous-only)
    fn is_eponymous(&self) -> bool {
        true
    }

    fn is_eponymous_only(&self) -> bool {
        true
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn create(&self, _ctx: &mut dyn VTabHostContext, _args: &[String]) -> Result<Box<dyn VirtualTable>> {
        Err(SqliteError::new(ErrorCode::Error, "no such module: prefixes"))
    }

    /// `prefixesConnect()`
    fn connect(&self, ctx: &mut dyn VTabHostContext, _args: &[String]) -> Result<Box<dyn VirtualTable>> {
        ctx.declare_vtab("CREATE TABLE prefixes(prefix TEXT, original_string TEXT HIDDEN)")?;
        ctx.set_vtab_config(VTabConfigOption::Innocuous)?;
        Ok(Box::new(PrefixesTable))
    }
}

struct PrefixesTable;

impl VirtualTable for PrefixesTable {
    /// `prefixesBestIndex()`: use a usable equality constraint against column 1
    /// (original_string) if there is one.
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        for (i, c) in info.constraints.iter().enumerate() {
            if c.i_column != 1 || c.op != VTabConstraintOp::Eq || !c.usable {
                continue;
            }
            info.constraint_usage[i].argv_index = 1;
            info.constraint_usage[i].omit = true;
            info.estimated_cost = 10.0;
            info.estimated_rows = 10;
            return Ok(());
        }
        info.estimated_cost = 1_000_000_000.0;
        info.estimated_rows = 1_000_000_000;
        Ok(())
    }

    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        Ok(Box::new(PrefixesCursor { rowid: 0, z_str: Vec::new(), n_prefix: -1 }))
    }
}

/// `struct prefixes_cursor`
struct PrefixesCursor {
    rowid: i64,
    /// `zStr`: the string to be prefixed (the text up to its first NUL)
    z_str: Vec<u8>,
    /// `nPrefix`: bytes in the current prefix; -1 at EOF (`prefixes.c:49`, trunk `59e6639`)
    n_prefix: isize,
}

impl PrefixesCursor {
    /// `sqlite3_result_text(ctx, zStr, n, 0)`: the first `n` bytes (a cut inside a UTF-8
    /// character keeps its bytes)
    fn text(&self, n: usize) -> Vec<u8> {
        self.z_str[..n.min(self.z_str.len())].to_vec()
    }
}

impl VirtualCursor for PrefixesCursor {
    /// `prefixesFilter()`
    fn filter(
        &mut self,
        _ctx: &mut dyn VTabHostContext,
        _idx_num: i32,
        _idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()> {
        self.z_str = match args.first() {
            Some(Value::Null) | None => Vec::new(),
            Some(v) => {
                let text = v.to_text_lossy().into_bytes();
                let end = text.iter().position(|&b| b == 0).unwrap_or(text.len());
                text[..end].to_vec()
            }
        };
        self.rowid = 0;
        self.n_prefix = self.z_str.len() as isize;
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        self.rowid += 1;
        // prefixes.c:126-136 (trunk 59e6639): remove one whole UTF-8 character at a time.
        if self.n_prefix == 0 {
            self.n_prefix = -1;
        } else {
            self.n_prefix -= 1;
            while self.n_prefix > 0 && (self.z_str[self.n_prefix as usize] & 0xc0) == 0x80 {
                self.n_prefix -= 1;
            }
        }
        Ok(())
    }

    fn eof(&self) -> bool {
        self.n_prefix < 0
    }

    /// `prefixesColumn()`
    fn column(&self, col_idx: usize) -> Result<Value> {
        let n = if col_idx == 0 { self.n_prefix.max(0) as usize } else { self.z_str.len() };
        Ok(Value::Text(String::from_utf8_lossy(&self.text(n)).into_owned()))
    }

    fn column_raw_text(&self, col_idx: usize) -> Option<Vec<u8>> {
        let n = if col_idx == 0 { self.n_prefix.max(0) as usize } else { self.z_str.len() };
        let bytes = self.text(n);
        std::str::from_utf8(&bytes).is_err().then_some(bytes)
    }

    fn rowid(&self) -> Result<i64> {
        Ok(self.rowid)
    }
}

/// `prefixLengthFunc()`: the length in characters of the longest prefix two strings share.
/// `None` stands for a NULL argument. (For input that is not well-formed UTF-8 the C function
/// can answer -1.)
pub fn prefix_length(left: Option<&[u8]>, right: Option<&[u8]>) -> i64 {
    let (Some(l), Some(r)) = (left, right) else { return 0 };
    // (the strings are C strings: reading past the end sees the NUL terminator)
    let at = |s: &[u8], i: usize| s.get(i).copied().unwrap_or(0);
    let n_byte = l.len().max(r.len());
    let mut n_ret = 0i64;
    let mut i = 0;
    while i < n_byte {
        if at(l, i) == 0 || at(l, i) != at(r, i) {
            break;
        }
        if at(l, i) & 0xC0 != 0x80 {
            n_ret += 1;
        }
        i += 1;
    }
    if at(l, i) & 0xC0 == 0x80 {
        n_ret -= 1;
    }
    n_ret
}
