//! The tokenizer interface of FTS3 (`fts3_tokenizer.h`, `fts3_tokenizer.c`) and the `simple`
//! tokenizer (`fts3_tokenizer1.c`).
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use sqliters_types::{ErrorCode, Result, SqliteError};

/// One token as `xNext` returns it.
#[derive(Debug, Clone)]
pub(crate) struct Token {
    pub text: Vec<u8>,
    pub start: usize,
    pub end: usize,
    pub position: i32,
}

/// `sqlite3_tokenizer_cursor`.
pub(crate) trait TokenizerCursor {
    /// `xNext`: `Ok(None)` is `SQLITE_DONE`.
    fn next(&mut self) -> Result<Option<Token>>;
    /// `xLanguageid` (iVersion>=1).
    fn set_languageid(&mut self, _langid: i32) -> Result<()> {
        Ok(())
    }
}

/// `sqlite3_tokenizer`: an instance created by `xCreate`.
pub(crate) trait Tokenizer: Send + Sync {
    /// `xOpen`.
    fn open(&self, input: &[u8]) -> Result<Box<dyn TokenizerCursor + '_>>;
    /// `pModule->iVersion>=1`
    fn version(&self) -> i32 {
        0
    }
}

/// `sqlite3_tokenizer_module`: `xCreate`.
pub(crate) trait TokenizerModule: Send + Sync {
    fn create(&self, args: &[String]) -> Result<Arc<dyn Tokenizer>>;
}

/// The modules a `fts3_tokenizer()` blob can name, process wide like a C pointer: the blob
/// holds the index.
fn handles() -> &'static Mutex<Vec<Arc<dyn TokenizerModule>>> {
    static H: std::sync::OnceLock<Mutex<Vec<Arc<dyn TokenizerModule>>>> = std::sync::OnceLock::new();
    H.get_or_init(|| Mutex::new(Vec::new()))
}

/// The hash of tokenizers of a connection (`Fts3HashWrapper.hash`).
#[derive(Default)]
pub struct TokenizerRegistry {
    map: Mutex<HashMap<String, Arc<dyn TokenizerModule>>>,
    /// `Fts3HashWrapper.pTabList`: the connected fts3/4 tables, the newest first, as
    /// `(id, schema, name, bDescIdx)`.
    tabs: Mutex<Vec<(u64, String, String, bool)>>,
    next_tab_id: std::sync::atomic::AtomicU64,
    /// `SQLITE_DBCONFIG_ENABLE_FTS3_TOKENIZER`
    enabled: std::sync::atomic::AtomicBool,
}

impl TokenizerRegistry {
    pub fn new() -> Self {
        let r = Self::default();
        // sqlite3_fts3_enable_parentheses starts at SQLITE_ENABLE_FTS3_PARENTHESIS (fts3_expr.c:78),
        // and "db->flags |= SQLITE_FTS3Tokenizer" at SQLITE_ENABLE_FTS3_TOKENIZER (main.c openDatabase)
        static PAREN_INIT: std::sync::Once = std::sync::Once::new();
        PAREN_INIT.call_once(|| {
            super::FTS3_ENABLE_PARENTHESES
                .store(sqliters_types::fts3_parenthesis_option(), std::sync::atomic::Ordering::Relaxed);
        });
        r.enabled.store(sqliters_types::fts3_tokenizer_option(), std::sync::atomic::Ordering::Relaxed);
        r.register("simple", Arc::new(SimpleModule));
        r.register("porter", Arc::new(super::porter::PorterModule));
        r.register("unicode61", Arc::new(super::unicode::UnicodeModule));
        r
    }

    pub(crate) fn register(&self, name: &str, m: Arc<dyn TokenizerModule>) {
        self.map.lock().unwrap_or_else(|e| e.into_inner()).insert(name.to_owned(), m);
    }

    /// Links a connected fts3/4 table into `pTabList` (fts3.c:2418); returns its id.
    pub(crate) fn tab_connected(&self, db: &str, name: &str, desc: bool) -> u64 {
        let id = self.next_tab_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.tabs.lock().unwrap_or_else(|e| e.into_inner()).insert(0, (id, db.to_owned(), name.to_owned(), desc));
        id
    }

    /// Unlinks a table at disconnect (fts3DisconnectMethod, fts3.c:174).
    pub(crate) fn tab_disconnected(&self, id: u64) {
        self.tabs.lock().unwrap_or_else(|e| e.into_inner()).retain(|t| t.0 != id);
    }

    /// The `bDescIdx` of the newest connected table `db.name` (fts3auxConfigureTable).
    pub(crate) fn tab_desc_idx(&self, db: &str, name: &str) -> Option<bool> {
        let g = self.tabs.lock().unwrap_or_else(|e| e.into_inner());
        g.iter().find(|t| t.2.eq_ignore_ascii_case(name) && t.1.eq_ignore_ascii_case(db)).map(|t| t.3)
    }

    /// `SQLITE_DBCONFIG_ENABLE_FTS3_TOKENIZER` (main.c, `SQLITE_FTS3Tokenizer`): queries or sets it.
    pub fn db_config_enable_fts3_tokenizer(&self, set: Option<bool>) -> bool {
        if let Some(v) = set {
            self.enabled.store(v, std::sync::atomic::Ordering::Relaxed);
        }
        self.enabled.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The 8 bytes of a module pointer (`&pPtr`, `sizeof(pPtr)`).
    pub(crate) fn module_handle(m: &Arc<dyn TokenizerModule>) -> [u8; 8] {
        let mut h = handles().lock().unwrap_or_else(|e| e.into_inner());
        let i = match h.iter().position(|x| Arc::ptr_eq(x, m)) {
            Some(i) => i,
            None => {
                h.push(Arc::clone(m));
                h.len() - 1
            }
        };
        (0x5555_0000_1000u64 + (i as u64) * 0x40).to_le_bytes()
    }

    fn module_of_handle(b: &[u8]) -> Option<Arc<dyn TokenizerModule>> {
        let v = u64::from_le_bytes(b.try_into().ok()?);
        let i = v.checked_sub(0x5555_0000_1000)?;
        if i % 0x40 != 0 {
            return None;
        }
        handles().lock().unwrap_or_else(|e| e.into_inner()).get((i / 0x40) as usize).cloned()
    }

    /// `intTestFunc` (fts3_tokenizer.c:419), SQLITE_TEST: registers "nosuchtokenizer" as the
    /// simple tokenizer when the tokenizer is enabled.
    pub fn internal_test(&self) -> &'static str {
        if self.db_config_enable_fts3_tokenizer(None) {
            if let Some(m) = self.find("simple") {
                self.register("nosuchtokenizer", m);
            }
        }
        "ok"
    }

    /// `fts3TokenizerFunc` (fts3_tokenizer.c:64): `fts3_tokenizer(name)` and
    /// `fts3_tokenizer(name, pointer)`.
    pub fn tokenizer_function(&self, args: &[sqliters_types::RuntimeValue]) -> Result<sqliters_types::Value> {
        use sqliters_types::Value;
        let enabled = self.db_config_enable_fts3_tokenizer(None);
        let err = |m: &str| SqliteError::new(ErrorCode::Error, m);
        let name: Option<Vec<u8>> = super::table::value_text_bytes(&args[0].value);
        let mut ptr: Option<Arc<dyn TokenizerModule>> = None;
        if args.len() == 2 {
            if enabled || args[1].is_from_bind() {
                let blob = super::table::value_text_bytes(&args[1].value).unwrap_or_default();
                let module = if name.is_some() && blob.len() == 8 { Self::module_of_handle(&blob) } else { None };
                let (Some(name), Some(module)) = (name.as_ref(), module) else {
                    return Err(err("argument type mismatch"));
                };
                let key = String::from_utf8_lossy(name).into_owned();
                let old = self.map.lock().unwrap_or_else(|e| e.into_inner()).insert(key, Arc::clone(&module));
                // sqlite3Fts3HashInsert returns the previous data: the same pointer is
                // taken for an allocation failure
                if old.is_some_and(|o| Arc::ptr_eq(&o, &module)) {
                    return Err(err("out of memory"));
                }
                ptr = Some(module);
            } else {
                return Err(err("fts3tokenize disabled"));
            }
        } else {
            if let Some(n) = name.as_ref() {
                ptr = self.find(&String::from_utf8_lossy(n));
            }
            if ptr.is_none() {
                let n = name.as_ref().map(|n| String::from_utf8_lossy(n).into_owned()).unwrap_or_default();
                return Err(err(&format!("unknown tokenizer: {n}")));
            }
        }
        if enabled || args[0].is_from_bind() {
            Ok(Value::Blob(Self::module_handle(&ptr.unwrap()).to_vec()))
        } else {
            Ok(Value::Null)
        }
    }

    pub(crate) fn find(&self, name: &str) -> Option<Arc<dyn TokenizerModule>> {
        self.map.lock().unwrap_or_else(|e| e.into_inner()).get(name).cloned()
    }
}

/// `sqlite3Fts3IsIdChar` (fts3_tokenizer.c:55).
pub(crate) fn is_id_char(c: u8) -> bool {
    c & 0x80 != 0
        || matches!(c, b'$' | b'0'..=b'9' | b'A'..=b'Z' | b'_' | b'a'..=b'z')
}

/// `sqlite3Fts3NextToken` (fts3_tokenizer.c:69): `(start, len)` within `s`.
pub(crate) fn next_token(s: &[u8], from: usize) -> Option<(usize, usize)> {
    let at = |i: usize| s.get(i).copied().unwrap_or(0);
    let mut z1 = from;
    loop {
        let c = at(z1);
        let z2;
        match c {
            0 => return None,
            b'\'' | b'"' | b'`' => {
                let mut z = z1;
                loop {
                    z += 1;
                    if at(z) == 0 {
                        break;
                    }
                    if at(z) != c {
                        continue;
                    }
                    z += 1;
                    if at(z) == c {
                        continue;
                    }
                    break;
                }
                z2 = z;
            }
            b'[' => {
                let mut z = z1 + 1;
                while at(z) != 0 && at(z) != b']' {
                    z += 1;
                }
                if at(z) != 0 {
                    z += 1;
                }
                z2 = z;
            }
            _ => {
                if is_id_char(c) {
                    let mut z = z1 + 1;
                    while is_id_char(at(z)) {
                        z += 1;
                    }
                    z2 = z;
                } else {
                    z1 += 1;
                    continue;
                }
            }
        }
        return Some((z1, z2 - z1));
    }
}

/// `sqlite3Fts3Dequote` (fts3.c:103).
pub(crate) fn dequote(z: &[u8]) -> Vec<u8> {
    let Some(&q0) = z.first() else { return Vec::new() };
    if matches!(q0, b'[' | b'\'' | b'"' | b'`') {
        let quote = if q0 == b'[' { b']' } else { q0 };
        let mut out = Vec::new();
        let mut i = 1;
        while i < z.len() && z[i] != 0 {
            if z[i] == quote {
                if z.get(i + 1).copied() != Some(quote) {
                    break;
                }
                out.push(quote);
                i += 2;
            } else {
                out.push(z[i]);
                i += 1;
            }
        }
        out
    } else {
        // stops at a NUL as the C string does
        z.iter().copied().take_while(|&c| c != 0).collect()
    }
}

/// `sqlite3Fts3InitTokenizer` (fts3_tokenizer.c:101). The error is the message C leaves in
/// `*pzErr`.
pub(crate) fn init_tokenizer(
    registry: &TokenizerRegistry,
    arg: &str,
) -> Result<Arc<dyn Tokenizer>> {
    let zcopy: Vec<u8> = arg.as_bytes().to_vec();
    let (zs, n) = next_token(&zcopy, 0).unwrap_or((0, 0));
    let name = dequote(&zcopy[zs..zs + n]);
    let name_s = String::from_utf8_lossy(&name).into_owned();
    let Some(m) = registry.find(&name_s) else {
        return Err(SqliteError::new(ErrorCode::Error, format!("unknown tokenizer: {name_s}")));
    };
    let mut args: Vec<String> = Vec::new();
    let mut z = zs + n + 1;
    while z < zcopy.len() {
        let Some((s, l)) = next_token(&zcopy, z) else { break };
        args.push(String::from_utf8_lossy(&dequote(&zcopy[s..s + l])).into_owned());
        z = s + l + 1;
    }
    m.create(&args).map_err(|_| SqliteError::new(ErrorCode::Error, "unknown tokenizer"))
}

/// `fts3_isalnum`.
fn is_alnum(c: u8) -> bool {
    c.is_ascii_alphanumeric()
}

/// `simple_tokenizer`.
struct Simple {
    /// `delim[]`: 0 = token character, nonzero = delimiter
    delim: [i8; 0x80],
}

struct SimpleModule;

impl TokenizerModule for SimpleModule {
    /// `simpleCreate` (fts3_tokenizer1.c:21)
    fn create(&self, args: &[String]) -> Result<Arc<dyn Tokenizer>> {
        let mut delim = [0i8; 0x80];
        if args.len() > 1 {
            for &ch in args[1].as_bytes() {
                if ch >= 0x80 {
                    return Err(SqliteError::new(ErrorCode::Error, "unknown tokenizer"));
                }
                delim[ch as usize] = 1;
            }
        } else {
            for i in 1..0x80usize {
                delim[i] = if !is_alnum(i as u8) { -1 } else { 0 };
            }
        }
        Ok(Arc::new(Simple { delim }))
    }
}

impl Simple {
    /// `simpleDelim`
    fn is_delim(&self, ch: u8) -> bool {
        ch < 0x80 && self.delim[ch as usize] != 0
    }
}

impl Tokenizer for Simple {
    fn open(&self, input: &[u8]) -> Result<Box<dyn TokenizerCursor + '_>> {
        // the cursor borrows the input: copy it so that the lifetime is the tokenizer's
        Ok(Box::new(OwnedSimpleCursor { t: self, input: input.to_vec(), offset: 0, token: 0 }))
    }
}

struct OwnedSimpleCursor<'a> {
    t: &'a Simple,
    input: Vec<u8>,
    offset: usize,
    token: i32,
}

impl TokenizerCursor for OwnedSimpleCursor<'_> {
    /// `simpleNext` (fts3_tokenizer1.c:117)
    fn next(&mut self) -> Result<Option<Token>> {
        let n = self.input.len();
        while self.offset < n {
            while self.offset < n && self.t.is_delim(self.input[self.offset]) {
                self.offset += 1;
            }
            let start = self.offset;
            while self.offset < n && !self.t.is_delim(self.input[self.offset]) {
                self.offset += 1;
            }
            if self.offset > start {
                let text: Vec<u8> = self.input[start..self.offset].iter().map(|c| c.to_ascii_lowercase()).collect();
                let pos = self.token;
                self.token += 1;
                return Ok(Some(Token { text, start, end: self.offset, position: pos }));
            }
        }
        Ok(None)
    }
}

