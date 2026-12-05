//! The test-only SQL functions of the FTS3 sources (`SQLITE_TEST`): `fts3_exprtest()` and
//! `fts3_exprtest_rebalance()` (fts3_expr.c:1127-1291) and the token list of
//! `fts3_tokenizer_test()` (fts3_tokenizer.c:239). The test fixture registers them.
#![forbid(unsafe_code)]

use sqliters_types::{ErrorCode, Result, RuntimeValue, SqliteError, Value};

use super::expr::*;
use super::table::value_text_bytes;
use std::sync::Arc;

use super::tokenizer::{Token, Tokenizer, TokenizerCursor, TokenizerModule, TokenizerRegistry, init_tokenizer};

fn err(msg: &str) -> SqliteError {
    SqliteError::new(ErrorCode::Error, msg)
}

/// `exprToString` (fts3_expr.c:1127)
fn expr_to_string(t: &ExprTree, e: Option<usize>, out: &mut Vec<u8>) {
    let Some(e) = e else { return };
    let n = &t.nodes[e];
    match n.e_type {
        FTSQUERY_PHRASE => {
            let ph = n.phrase.as_ref().unwrap();
            out.extend_from_slice(format!("PHRASE {} 0", ph.i_column).as_bytes());
            for tok in &ph.tokens {
                out.push(b' ');
                out.extend_from_slice(&tok.z);
                if tok.is_prefix {
                    out.push(b'+');
                }
            }
            return;
        }
        FTSQUERY_NEAR => out.extend_from_slice(format!("NEAR/{} ", n.n_near).as_bytes()),
        FTSQUERY_NOT => out.extend_from_slice(b"NOT "),
        FTSQUERY_AND => out.extend_from_slice(b"AND "),
        FTSQUERY_OR => out.extend_from_slice(b"OR "),
        _ => {}
    }
    out.push(b'{');
    expr_to_string(t, n.left, out);
    out.extend_from_slice(b"} {");
    expr_to_string(t, n.right, out);
    out.push(b'}');
}

/// `fts3ExprTestCommon` (fts3_expr.c:1196): `fts3_exprtest(tokenizer, expr, col1, ...)`.
pub fn fts3_exprtest(reg: &TokenizerRegistry, rebalance: bool, args: &[RuntimeValue]) -> Result<RuntimeValue> {
    if args.len() < 3 {
        return Err(err("Usage: fts3_exprtest(tokenizer, expr, col1, ..."));
    }
    let z_tokenizer = value_text_bytes(&args[0].value).map(|b| String::from_utf8_lossy(&b).into_owned());
    // sqlite3Fts3InitTokenizer(pHash, zTokenizer, ...): a NULL name is the empty string
    let tok = init_tokenizer(reg, z_tokenizer.as_deref().unwrap_or(""))?;
    let z_expr = value_text_bytes(&args[1].value);
    let az_col: Vec<String> = args[2..]
        .iter()
        .map(|a| value_text_bytes(&a.value).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default())
        .collect();
    let n_col = az_col.len();
    let tree = match &z_expr {
        None => ExprTree::default(),
        Some(z) => {
            if rebalance {
                expr_parse(&*tok, 0, &az_col, false, n_col, n_col as i32, z)
                    .map_err(|_| err("Error parsing expression"))?
            } else {
                match expr_parse_unbalanced(&*tok, 0, &az_col, false, n_col, n_col as i32, z) {
                    Ok(t) => t,
                    Err(_) => return Err(err("Error parsing expression")),
                }
            }
        }
    };
    if expr_check_depth(&tree, tree.root, SQLITE_FTS3_MAX_EXPR_DEPTH).is_err() {
        return Err(err("Expression nested too deep"));
    }
    let mut buf = Vec::new();
    expr_to_string(&tree, tree.root, &mut buf);
    Ok(RuntimeValue::plain(Value::Text(String::from_utf8_lossy(&buf).into_owned())))
}

/// `testFunc` (fts3_tokenizer.c:239): the tokens `(position, token text, input substring)`.
pub fn fts3_tokenizer_test_tokens(
    reg: &TokenizerRegistry,
    args: &[RuntimeValue],
) -> Result<Vec<(i32, Vec<u8>, Vec<u8>)>> {
    if args.len() < 2 {
        return Err(err("insufficient arguments"));
    }
    let name = value_text_bytes(&args[0].value).unwrap_or_default();
    let name_s = String::from_utf8_lossy(&name).into_owned();
    let input = value_text_bytes(&args[args.len() - 1].value).unwrap_or_default();
    let Some(m) = reg.find(&name_s) else {
        return Err(err(&format!("unknown tokenizer: {name_s}")));
    };
    let az: Vec<String> = args[1..args.len() - 1]
        .iter()
        .map(|a| value_text_bytes(&a.value).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default())
        .collect();
    let tok = m.create(&az).map_err(|_| err("error in xCreate()"))?;
    let mut cur = tok.open(&input).map_err(|_| err("error in xOpen()"))?;
    if tok.version() >= 1 {
        cur.set_languageid(0).map_err(|_| err("error in xOpen()"))?;
    }
    let mut out = Vec::new();
    while let Ok(Some(t)) = cur.next() {
        let orig = input[t.start.min(input.len())..t.end.min(input.len())].to_vec();
        out.push((t.position, t.text, orig));
    }
    Ok(out)
}

/// `fts3_test_varint_cmd` (fts3_test.c:524): the error text, if the round trip fails.
pub fn fts3_test_varint(w: i64) -> std::result::Result<(), String> {
    let mut buf = Vec::new();
    let n = super::util::put_varint(&mut buf, w);
    let (w2, n2) = super::util::get_varint(&buf, 0);
    if w != w2 || n != n2 {
        return Err(format!("error testing {w}"));
    }
    if (0..=2147483647).contains(&w) {
        let (i, n2) = super::util::get_varint32(&buf, 0);
        if w as i32 != i || n != n2 {
            return Err(format!("error testing {w} (32-bit)"));
        }
    }
    Ok(())
}

/// A phrase of `fts3_near_match` (`NearPhrase`): the NEAR distance that precedes it and
/// its tokens.
pub struct NearPhrase {
    pub n_near: i32,
    pub tokens: Vec<Vec<u8>>,
}

/// `nm_phrase_match` (fts3_test.c:53)
fn nm_phrase_match(p: &NearPhrase, doc: &[Vec<u8>], at: usize) -> bool {
    for (ii, tok) in p.tokens.iter().enumerate() {
        let d = &doc[at + ii];
        if tok.last() == Some(&b'*') {
            if d.len() < tok.len() - 1 || d[..tok.len() - 1] != tok[..tok.len() - 1] {
                return false;
            }
        } else if d != tok {
            return false;
        }
    }
    true
}

/// `nm_near_chain` (fts3_test.c:73)
fn nm_near_chain(dir: i32, doc: &[Vec<u8>], pos: i64, phrases: &[NearPhrase], i_phrase: usize) -> bool {
    let n_near;
    if dir == 1 {
        if i_phrase + 1 == phrases.len() {
            return true;
        }
        n_near = phrases[i_phrase + 1].n_near as i64;
    } else {
        if i_phrase == 0 {
            return true;
        }
        n_near = phrases[i_phrase].n_near as i64;
    }
    let prev = &phrases[i_phrase];
    let i2 = (i_phrase as i64 + dir as i64) as usize;
    let p = &phrases[i2];
    let mut start = pos - n_near - p.tokens.len() as i64;
    let mut stop = pos + n_near + prev.tokens.len() as i64;
    if start < 0 {
        start = 0;
    }
    if stop > doc.len() as i64 - p.tokens.len() as i64 {
        stop = doc.len() as i64 - p.tokens.len() as i64;
    }
    let mut ii = start;
    while ii <= stop {
        if nm_phrase_match(p, doc, ii as usize) && nm_near_chain(dir, doc, ii, phrases, i2) {
            return true;
        }
        ii += 1;
    }
    false
}

/// `nm_match_count` (fts3_test.c:117)
fn nm_match_count(doc: &[Vec<u8>], phrases: &[NearPhrase], i_phrase: usize) -> i32 {
    let p = &phrases[i_phrase];
    let mut n_occ = 0;
    let mut ii = 0i64;
    while ii < doc.len() as i64 + 1 - p.tokens.len() as i64 {
        if nm_phrase_match(p, doc, ii as usize)
            && nm_near_chain(1, doc, ii, phrases, i_phrase)
            && nm_near_chain(-1, doc, ii, phrases, i_phrase)
        {
            n_occ += 1;
        }
        ii += 1;
    }
    n_occ
}

/// The counting of `fts3_near_match_cmd` (fts3_test.c:146): per-phrase match counts.
pub fn fts3_near_match_counts(doc: &[Vec<u8>], phrases: &[NearPhrase]) -> Vec<i32> {
    (0..phrases.len()).map(|i| nm_match_count(doc, phrases, i)).collect()
}

/// `testTokenizerModule` (fts3_test.c:340-480): ASCII letters only, lower-cased unless the
/// language id is odd; a language id of 100 or more is an error.
struct TestTokenizerModule;
struct TestTokenizer;
struct TestTokenizerCursor {
    input: Vec<u8>,
    i_input: usize,
    i_token: i32,
    i_langid: i32,
}

impl TokenizerModule for TestTokenizerModule {
    fn create(&self, _args: &[String]) -> Result<Arc<dyn Tokenizer>> {
        Ok(Arc::new(TestTokenizer))
    }
}

impl Tokenizer for TestTokenizer {
    fn open(&self, input: &[u8]) -> Result<Box<dyn TokenizerCursor + '_>> {
        Ok(Box::new(TestTokenizerCursor { input: input.to_vec(), i_input: 0, i_token: 0, i_langid: 0 }))
    }
    fn version(&self) -> i32 {
        1
    }
}

impl TokenizerCursor for TestTokenizerCursor {
    /// `testTokenizerNext`
    fn next(&mut self) -> Result<Option<Token>> {
        let n = self.input.len();
        let mut p = self.i_input;
        while p < n && !self.input[p].is_ascii_alphabetic() {
            p += 1;
        }
        if p == n {
            return Ok(None);
        }
        let start = p;
        while p < n && self.input[p].is_ascii_alphabetic() {
            p += 1;
        }
        let text: Vec<u8> = if self.i_langid & 1 != 0 {
            self.input[start..p].to_vec()
        } else {
            self.input[start..p].iter().map(|c| c.to_ascii_lowercase()).collect()
        };
        self.i_token += 1;
        self.i_input = p;
        Ok(Some(Token { text, start, end: p, position: self.i_token }))
    }
    /// `testTokenizerLanguage`
    fn set_languageid(&mut self, langid: i32) -> Result<()> {
        self.i_langid = langid;
        if langid >= 100 {
            return Err(SqliteError::new(ErrorCode::Error, "SQL logic error"));
        }
        Ok(())
    }
}

/// `fts3_test_tokenizer_cmd` (fts3_test.c:495): the blob of the pointer to the test module.
pub fn fts3_test_tokenizer_blob() -> Vec<u8> {
    static MODULE: std::sync::OnceLock<Arc<dyn TokenizerModule>> = std::sync::OnceLock::new();
    let m = MODULE.get_or_init(|| Arc::new(TestTokenizerModule));
    TokenizerRegistry::module_handle(m).to_vec()
}
