//! The text editing behind `ALTER TABLE ... DROP CONSTRAINT`, `ALTER ... DROP NOT NULL`,
//! `ALTER ... SET NOT NULL` and `ALTER TABLE ... ADD CHECK` (alter.c: getConstraintToken,
//! getWhitespace, getConstraint, quotedCompare, skipCreateTable, dropConstraintFunc,
//! addConstraintFunc, findConstraintFunc, alterRtrimConstraint). They work on the tokens of the
//! stored CREATE TABLE text exactly as C's tokenizer splits it.

use sqliters_codegen::tk::{
    TK_AS, TK_CHECK, TK_COLLATE, TK_COMMA, TK_COMMENT, TK_CONSTRAINT, TK_DEFAULT, TK_FOREIGN,
    TK_GENERATED, TK_ILLEGAL, TK_LP, TK_NOT, TK_PRIMARY, TK_REFERENCES, TK_RP, TK_SPACE,
    TK_UNIQUE,
};
use sqliters_codegen::tokenize::sqlite3_get_token;

/// `&z[off..]`, empty past the end (C reads the NUL terminator there).
fn at(z: &[u8], off: usize) -> &[u8] {
    z.get(off..).unwrap_or(&[])
}

/// getConstraintToken: the next token after any whitespace and comments; a parenthesised
/// group counts as one TK_LP token.
fn get_constraint_token(z: &[u8]) -> (usize, u8) {
    let mut off = 0usize;
    let mut t;
    loop {
        let (n, tt) = sqlite3_get_token(at(z, off));
        off += n;
        t = tt;
        if t != TK_SPACE && t != TK_COMMENT {
            break;
        }
    }
    if t == TK_LP {
        let mut nest = 1;
        while nest > 0 {
            let (n, tt) = sqlite3_get_token(at(z, off));
            off += n;
            t = tt;
            if t == TK_LP {
                nest += 1;
            } else if t == TK_RP {
                t = TK_LP;
                nest -= 1;
            } else if t == TK_ILLEGAL {
                break;
            }
        }
    }
    (off, t)
}

/// getWhitespace: the bytes of leading whitespace and comments.
fn get_whitespace(z: &[u8]) -> usize {
    let mut ret = 0usize;
    loop {
        let (n, t) = sqlite3_get_token(at(z, ret));
        if t != TK_SPACE && t != TK_COMMENT {
            break;
        }
        ret += n;
    }
    ret
}

/// getConstraint: the bytes up to the end of the constraint whose second token starts `z`.
fn get_constraint(z: &[u8], tok: u8) -> usize {
    let mut off = 0usize;
    let mut etok = tok;
    if etok == TK_FOREIGN {
        off = get_constraint(z, 0);
        let (n, t) = get_constraint_token(at(z, off));
        off += n;
        etok = t;
    }
    if etok == TK_REFERENCES {
        let (n, _) = get_constraint_token(at(z, off));
        off += n;
    }
    loop {
        let (n, t) = get_constraint_token(at(z, off));
        if matches!(
            t,
            TK_CONSTRAINT
                | TK_PRIMARY
                | TK_NOT
                | TK_UNIQUE
                | TK_CHECK
                | TK_DEFAULT
                | TK_COLLATE
                | TK_REFERENCES
                | TK_FOREIGN
                | TK_RP
                | TK_COMMA
                | TK_ILLEGAL
                | TK_AS
                | TK_GENERATED
        ) {
            break;
        }
        off += n;
    }
    off
}

/// sqlite3Dequote on a copy of the token.
fn dequote(tok: &[u8]) -> Vec<u8> {
    let Some(&q) = tok.first() else {
        return Vec::new();
    };
    let close = match q {
        b'"' | b'\'' | b'`' => q,
        b'[' => b']',
        _ => return tok.to_vec(),
    };
    let mut out = Vec::with_capacity(tok.len());
    let mut i = 1usize;
    while i < tok.len() {
        if tok[i] == close {
            if close != b']' && tok.get(i + 1) == Some(&close) {
                out.push(close);
                i += 2;
                continue;
            }
            break;
        }
        out.push(tok[i]);
        i += 1;
    }
    out
}

/// quotedCompare: whether the (possibly quoted) name token equals `cmp` (sqlite3_stricmp).
fn quoted_equal(t: u8, tok: &[u8], cmp: &str) -> bool {
    if t == TK_ILLEGAL {
        return false;
    }
    // (the copy ends at a NUL byte, as C's string functions do)
    let tok = tok.split(|&b| b == 0).next().unwrap_or(&[]);
    dequote(tok).eq_ignore_ascii_case(cmp.as_bytes())
}

/// skipCreateTable: the offset just past the first "(", or `None` (SQLITE_CORRUPT).
fn skip_create_table(z: &[u8]) -> Option<usize> {
    let mut off = 0usize;
    loop {
        let (n, t) = sqlite3_get_token(at(z, off));
        off += n;
        if t == TK_LP {
            return Some(off);
        }
        if t == TK_ILLEGAL {
            return None;
        }
    }
}

/// The error of one of the functions: a message (SQLITE_ERROR) or SQLITE_CORRUPT.
#[derive(Debug)]
pub(crate) enum ConsError {
    Message(String),
    Corrupt,
}

/// What sqlite_drop_constraint removes: the NOT NULL of a column (by index) or a named
/// constraint.
pub(crate) enum DropTarget<'a> {
    NotNull(i64),
    Name(&'a str),
}

fn text(z: &[u8]) -> String {
    String::from_utf8_lossy(z).into_owned()
}

/// dropConstraintFunc: `sqlite_drop_constraint(SQL, INT|TEXT)`.
pub(crate) fn drop_constraint(sql: &str, target: &DropTarget<'_>) -> Result<String, ConsError> {
    let z = sql.as_bytes();
    let Some(mut off) = skip_create_table(z) else {
        return Err(ConsError::Corrupt);
    };
    let (cons, not_null) = match *target {
        DropTarget::NotNull(i) => (None, i),
        DropTarget::Name(n) => (Some(n), -1),
    };
    let mut start = 0usize;
    let mut end: i64 = 0;
    let mut ii: i64 = 0;
    while end == 0 {
        loop {
            start = off;
            let (n, t0) = get_constraint_token(at(z, off));
            off += n;
            let mut t = t0;
            if t == TK_CONSTRAINT && (cons.is_some() || not_null == ii) {
                off += get_whitespace(at(z, off));
                let (ntok, tn) = get_constraint_token(at(z, off));
                let equal = cons.is_some_and(|c| quoted_equal(tn, &at(z, off)[..ntok.min(at(z, off).len())], c));
                off += ntok;
                let (ntok, tn) = get_constraint_token(at(z, off));
                t = tn;
                if matches!(
                    t,
                    TK_CONSTRAINT | TK_DEFAULT | TK_COLLATE | TK_COMMA | TK_RP | TK_GENERATED | TK_AS
                ) {
                    t = TK_CHECK;
                } else {
                    off += ntok;
                    off += get_constraint(at(z, off), t);
                }
                if equal || (not_null >= 0 && t == TK_NOT) {
                    if t != TK_NOT && t != TK_CHECK && t != TK_REFERENCES && t != TK_FOREIGN {
                        return Err(ConsError::Message(format!(
                            "constraint may not be dropped: {}",
                            cons.unwrap_or("")
                        )));
                    }
                    end = off as i64;
                    break;
                }
            } else if t == TK_NOT && not_null == ii {
                end = (off + get_constraint(at(z, off), 0)) as i64;
                break;
            } else if t == TK_RP || t == TK_ILLEGAL {
                end = -1;
                break;
            } else if t == TK_COMMA {
                break;
            }
        }
        ii += 1;
    }
    if end <= 0 {
        return match cons {
            Some(c) => Err(ConsError::Message(format!("no such constraint: {c}"))),
            // (a DROP NOT NULL on a column that is not NOT NULL is not an error)
            None => Ok(sql.to_owned()),
        };
    }
    let mut end = end as usize;
    let mut space = " ";
    end += get_whitespace(at(z, end));
    let (_, t) = sqlite3_get_token(at(z, end));
    if t == TK_RP || t == TK_COMMA {
        space = "";
        if start > 0 && z[start - 1] == b',' {
            start -= 1;
        }
    }
    let mut out = text(&z[..start.min(z.len())]);
    out.push_str(space);
    out.push_str(&text(at(z, end)));
    Ok(out)
}

/// addConstraintFunc: `sqlite_add_constraint(SQL, CONSTRAINT-TEXT, ICOL)`: the constraint text
/// at the end of the ICOL-th column definition, or after the last definition when ICOL < 0.
pub(crate) fn add_constraint(sql: &str, cons: &str, icol: i64) -> Result<String, ConsError> {
    let z = sql.as_bytes();
    let Some(mut off) = skip_create_table(z) else {
        return Err(ConsError::Corrupt);
    };
    let mut t = 0u8;
    let mut ii: i64 = 0;
    while ii <= icol || (icol < 0 && t != TK_RP) {
        let (n, tt) = get_constraint_token(at(z, off));
        off += n;
        t = tt;
        loop {
            let (ntok, tt) = get_constraint_token(at(z, off));
            t = tt;
            if t == TK_COMMA || t == TK_RP {
                break;
            }
            if t == TK_ILLEGAL {
                return Err(ConsError::Corrupt);
            }
            off += ntok;
        }
        ii += 1;
    }
    off += get_whitespace(at(z, off));
    let off = off.min(z.len());
    let mut out = text(&z[..off]);
    if icol < 0 {
        out.push(',');
    }
    out.push(' ');
    out.push_str(cons);
    out.push_str(&text(&z[off..]));
    Ok(out)
}

/// findConstraintFunc: whether the CREATE TABLE text has a constraint named `name`.
pub(crate) fn find_constraint(sql: &str, name: &str) -> bool {
    let z = sql.as_bytes();
    let mut off = 0usize;
    let mut t = 0u8;
    while t != TK_LP && t != TK_ILLEGAL {
        let (n, tt) = sqlite3_get_token(at(z, off));
        off += n;
        t = tt;
    }
    loop {
        let (n, tt) = get_constraint_token(at(z, off));
        off += n;
        if tt == TK_CONSTRAINT {
            off += get_whitespace(at(z, off));
            let (ntok, tn) = get_constraint_token(at(z, off));
            let rest = at(z, off);
            if quoted_equal(tn, &rest[..ntok.min(rest.len())], name) {
                return true;
            }
        } else if tt == TK_ILLEGAL {
            break;
        }
    }
    false
}

/// alterRtrimConstraint: the constraint text without trailing whitespace and "--" comments.
pub(crate) fn rtrim_constraint(cons: &str) -> &str {
    let z = cons.as_bytes();
    let mut off = 0usize;
    let mut end = 0usize;
    loop {
        let (n, t) = sqlite3_get_token(at(z, off));
        if t == TK_ILLEGAL {
            break;
        }
        if t != TK_SPACE && (t != TK_COMMENT || z.get(off) != Some(&b'-')) {
            end = off + n;
        }
        off += n;
    }
    let end = end.min(z.len());
    if cons.is_char_boundary(end) { &cons[..end] } else { cons }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drop_named_check() {
        let s = "CREATE TABLE t1(a, b CONSTRAINT abc CHECK(t1.a != t1.b))";
        assert_eq!(drop_constraint(s, &DropTarget::Name("abc")).unwrap(), "CREATE TABLE t1(a, b)");
        let s = "CREATE TABLE t1(a, b CONSTRAINT abc CHECK(t1.a != t1.b)NOT NULL)";
        assert_eq!(drop_constraint(s, &DropTarget::Name("abc")).unwrap(), "CREATE TABLE t1(a, b NOT NULL)");
        let s = "CREATE TABLE t1(a, b,CONSTRAINT abc CHECK(t1.a != t1.b),PRIMARY KEY(a))";
        assert_eq!(drop_constraint(s, &DropTarget::Name("abc")).unwrap(), "CREATE TABLE t1(a, b,PRIMARY KEY(a))");
    }

    #[test]
    fn add_and_find() {
        let s = "CREATE TABLE t1(a, b)";
        assert_eq!(add_constraint(s, "CHECK (a>0)", -1).unwrap(), "CREATE TABLE t1(a, b, CHECK (a>0))");
        assert_eq!(add_constraint(s, "NOT NULL", 0).unwrap(), "CREATE TABLE t1(a NOT NULL, b)");
        assert!(find_constraint("CREATE TABLE t(a CONSTRAINT \"Abc\" CHECK(a))", "abc"));
        assert!(!find_constraint("CREATE TABLE t(a CHECK(a))", "abc"));
        assert_eq!(rtrim_constraint("NOT NULL  -- x\n "), "NOT NULL");
    }
}
