//! The test-only SQL functions of the FTS3 sources (`SQLITE_TEST`): `fts3_exprtest()` and
//! `fts3_exprtest_rebalance()` (fts3_expr.c:1127-1291) and the token list of
//! `fts3_tokenizer_test()` (fts3_tokenizer.c:239). The test fixture registers them.
#![forbid(unsafe_code)]

use sqliters_types::{ErrorCode, Result, RuntimeValue, SqliteError, Value};

use super::expr::*;
use super::table::value_text_bytes;
use super::tokenizer::{TokenizerRegistry, init_tokenizer};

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
