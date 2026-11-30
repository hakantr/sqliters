//! ext/misc/normalize.c (`sqlite3_normalize`), which testfixture links: its own tokenizer
//! classes every token as a space, a name, a literal, punctuation or an error, then the text
//! is rebuilt lower-cased with literals replaced by `?` and `in(...)` lists by `in(?,?,?)`.

const TK_SPACE: u8 = 0;
const TK_NAME: u8 = 1;
const TK_LITERAL: u8 = 2;
const TK_PUNCT: u8 = 3;
const TK_ERROR: u8 = 4;

const CC_X: u8 = 0;
const CC_KYWD: u8 = 1;
const CC_ID: u8 = 2;
const CC_DIGIT: u8 = 3;
const CC_DOLLAR: u8 = 4;
const CC_VARALPHA: u8 = 5;
const CC_VARNUM: u8 = 6;
const CC_SPACE: u8 = 7;
const CC_QUOTE: u8 = 8;
const CC_QUOTE2: u8 = 9;
const CC_PIPE: u8 = 10;
const CC_MINUS: u8 = 11;
const CC_LT: u8 = 12;
const CC_GT: u8 = 13;
const CC_EQ: u8 = 14;
const CC_BANG: u8 = 15;
const CC_SLASH: u8 = 16;
const CC_LP: u8 = 17;
const CC_RP: u8 = 18;
const CC_SEMI: u8 = 19;
const CC_PLUS: u8 = 20;
const CC_STAR: u8 = 21;
const CC_PERCENT: u8 = 22;
const CC_COMMA: u8 = 23;
const CC_AND: u8 = 24;
const CC_TILDA: u8 = 25;
const CC_DOT: u8 = 26;

#[rustfmt::skip]
const AI_CLASS: [u8; 256] = [
    27, 27, 27, 27, 27, 27, 27, 27, 27,  7,  7, 27,  7,  7, 27, 27,
    27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27,
     7, 15,  8,  5,  4, 22, 24,  8, 17, 18, 21, 20, 23, 11, 26, 16,
     3,  3,  3,  3,  3,  3,  3,  3,  3,  3,  5, 19, 12, 14, 13,  6,
     5,  1,  1,  1,  1,  1,  1,  1,  1,  1,  1,  1,  1,  1,  1,  1,
     1,  1,  1,  1,  1,  1,  1,  1,  0,  1,  1,  9, 27, 27, 27,  1,
     8,  1,  1,  1,  1,  1,  1,  1,  1,  1,  1,  1,  1,  1,  1,  1,
     1,  1,  1,  1,  1,  1,  1,  1,  0,  1,  1, 27, 10, 27, 25, 27,
     2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,
     2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,
     2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,
     2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,
     2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,
     2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,
     2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,
     2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,  2,
];

/// sqlite3CtypeMap of normalize.c.
fn ctype(c: u8) -> u8 {
    match c {
        0x09..=0x0d | b' ' => 0x01,
        b'"' | b'\'' | b'[' | b'`' => 0x80,
        b'$' | b'_' => 0x40,
        b'0'..=b'9' => 0x0c,
        b'A'..=b'F' => 0x0a,
        b'G'..=b'Z' => 0x02,
        b'a'..=b'f' => 0x2a,
        b'g'..=b'z' => 0x22,
        0x80..=0xff => 0x40,
        _ => 0,
    }
}

fn is_space(c: u8) -> bool {
    ctype(c) & 0x01 != 0
}
fn is_digit(c: u8) -> bool {
    ctype(c) & 0x04 != 0
}
fn is_xdigit(c: u8) -> bool {
    ctype(c) & 0x08 != 0
}
fn id_char(c: u8) -> bool {
    ctype(c) & 0x46 != 0
}

/// normalize.c sqlite3GetToken: the length of the token at `z[0]` and its class. Reading
/// past the end of `z` yields C's NUL terminator.
fn get_token(z: &[u8]) -> (usize, u8) {
    let at = |i: usize| -> u8 { z.get(i).copied().unwrap_or(0) };
    let mut i: usize;
    match AI_CLASS[usize::from(at(0))] {
        CC_SPACE => {
            i = 1;
            while is_space(at(i)) {
                i += 1;
            }
            return (i, TK_SPACE);
        }
        CC_MINUS => {
            if at(1) == b'-' {
                i = 2;
                while at(i) != 0 && at(i) != b'\n' {
                    i += 1;
                }
                return (i, TK_SPACE);
            }
            return (1, TK_PUNCT);
        }
        CC_LP | CC_RP | CC_SEMI | CC_PLUS | CC_STAR | CC_PERCENT | CC_COMMA | CC_AND | CC_TILDA => {
            return (1, TK_PUNCT);
        }
        CC_SLASH => {
            if at(1) != b'*' || at(2) == 0 {
                return (1, TK_PUNCT);
            }
            i = 3;
            let mut c = at(2);
            while (c != b'*' || at(i) != b'/') && {
                c = at(i);
                c != 0
            } {
                i += 1;
            }
            if c != 0 {
                i += 1;
            }
            return (i, TK_SPACE);
        }
        CC_EQ => return (1 + usize::from(at(1) == b'='), TK_PUNCT),
        CC_LT => {
            return match at(1) {
                b'=' | b'>' | b'<' => (2, TK_PUNCT),
                _ => (1, TK_PUNCT),
            };
        }
        CC_GT => {
            return match at(1) {
                b'=' | b'>' => (2, TK_PUNCT),
                _ => (1, TK_PUNCT),
            };
        }
        CC_BANG => {
            return if at(1) != b'=' { (1, TK_ERROR) } else { (2, TK_PUNCT) };
        }
        CC_PIPE => return if at(1) != b'|' { (1, TK_PUNCT) } else { (2, TK_PUNCT) },
        CC_QUOTE => {
            let delim = at(0);
            i = 1;
            let mut c;
            loop {
                c = at(i);
                if c == 0 {
                    break;
                }
                if c == delim {
                    if at(i + 1) == delim {
                        i += 1;
                    } else {
                        break;
                    }
                }
                i += 1;
            }
            return if c == b'\'' {
                (i + 1, TK_LITERAL)
            } else if c != 0 {
                (i + 1, TK_NAME)
            } else {
                (i, TK_ERROR)
            };
        }
        CC_DOT if !is_digit(at(1)) => return (1, TK_PUNCT),
        CC_DOT | CC_DIGIT => {
            let mut t = TK_LITERAL;
            if at(0) == b'0' && (at(1) == b'x' || at(1) == b'X') && is_xdigit(at(2)) {
                i = 3;
                while is_xdigit(at(i)) {
                    i += 1;
                }
                return (i, t);
            }
            i = 0;
            while is_digit(at(i)) {
                i += 1;
            }
            if at(i) == b'.' {
                i += 1;
                while is_digit(at(i)) {
                    i += 1;
                }
            }
            if (at(i) == b'e' || at(i) == b'E')
                && (is_digit(at(i + 1)) || ((at(i + 1) == b'+' || at(i + 1) == b'-') && is_digit(at(i + 2))))
            {
                i += 2;
                while is_digit(at(i)) {
                    i += 1;
                }
            }
            while id_char(at(i)) {
                t = TK_ERROR;
                i += 1;
            }
            return (i, t);
        }
        CC_QUOTE2 => {
            i = 1;
            let mut c = at(0);
            while c != b']' && {
                c = at(i);
                c != 0
            } {
                i += 1;
            }
            return (i, if c == b']' { TK_NAME } else { TK_ERROR });
        }
        CC_VARNUM => {
            i = 1;
            while is_digit(at(i)) {
                i += 1;
            }
            return (i, TK_LITERAL);
        }
        CC_DOLLAR | CC_VARALPHA => {
            let mut n = 0;
            let mut t = TK_LITERAL;
            i = 1;
            loop {
                let c = at(i);
                if c == 0 {
                    break;
                }
                if id_char(c) {
                    n += 1;
                } else if c == b'(' && n > 0 {
                    loop {
                        i += 1;
                        let c2 = at(i);
                        if c2 == 0 || is_space(c2) || c2 == b')' {
                            break;
                        }
                    }
                    if at(i) == b')' {
                        i += 1;
                    } else {
                        t = TK_ERROR;
                    }
                    break;
                } else if c == b':' && at(i + 1) == b':' {
                    i += 1;
                } else {
                    break;
                }
                i += 1;
            }
            if n == 0 {
                t = TK_ERROR;
            }
            return (i, t);
        }
        CC_KYWD => {
            i = 1;
            while AI_CLASS[usize::from(at(i))] <= CC_KYWD {
                i += 1;
            }
            if id_char(at(i)) {
                i += 1;
            } else {
                return (i, TK_NAME);
            }
        }
        CC_X => {
            if at(1) == b'\'' {
                let mut t = TK_LITERAL;
                i = 2;
                while is_xdigit(at(i)) {
                    i += 1;
                }
                if at(i) != b'\'' || i % 2 != 0 {
                    t = TK_ERROR;
                    while at(i) != 0 && at(i) != b'\'' {
                        i += 1;
                    }
                }
                if at(i) != 0 {
                    i += 1;
                }
                return (i, t);
            }
            i = 1;
        }
        CC_ID => i = 1,
        _ => return (1, TK_ERROR),
    }
    while id_char(at(i)) {
        i += 1;
    }
    (i, TK_NAME)
}

/// `sqlite3_normalize(zSql)`; `None` when a token is an error.
pub(crate) fn sqlite3_normalize(sql: &str) -> Option<String> {
    let src = sql.as_bytes();
    let src = match src.iter().position(|&b| b == 0) {
        Some(p) => &src[..p],
        None => src,
    };
    let mut z: Vec<u8> = Vec::with_capacity(src.len() + 2);
    let mut i = 0usize;
    while i < src.len() {
        let (n, t) = get_token(&src[i..]);
        let n = n.max(1).min(src.len() - i);
        match t {
            TK_SPACE => {}
            TK_ERROR => return None,
            TK_LITERAL => z.push(b'?'),
            TK_PUNCT | TK_NAME => {
                let tok = &src[i..i + n];
                let mut literal_null = false;
                if n == 4 && tok.eq_ignore_ascii_case(b"NULL") {
                    let j = z.len();
                    let after_is = j >= 3 && &z[j - 2..j] == b"is" && !id_char(z[j - 3]);
                    let after_not = j >= 4 && &z[j - 3..j] == b"not" && !id_char(z[j - 4]);
                    literal_null = !(after_is || after_not);
                }
                if literal_null {
                    z.push(b'?');
                } else {
                    if z.last().is_some_and(|&c| id_char(c)) && id_char(tok[0]) {
                        z.push(b' ');
                    }
                    z.extend(tok.iter().map(u8::to_ascii_lowercase));
                }
            }
            _ => {}
        }
        i += n;
    }
    while z.last() == Some(&b' ') {
        z.pop();
    }
    if z.last().is_some_and(|&c| c != b';') {
        z.push(b';');
    }
    // second pass: "in(...)" that is not a SELECT / WITH becomes "in(?,?,?)"
    let mut i = 0usize;
    while i < z.len() {
        let Some(rel) = z[i..].windows(3).position(|w| w == b"in(") else {
            break;
        };
        let zin = i + rel;
        let n = zin + 3;
        i = n;
        if n > 3 && id_char(z[zin - 1]) {
            continue;
        }
        let rest = &z[zin..];
        if rest.starts_with(b"in(select") && !id_char(rest.get(9).copied().unwrap_or(0)) {
            continue;
        }
        if rest.starts_with(b"in(with") && !id_char(rest.get(7).copied().unwrap_or(0)) {
            continue;
        }
        let mut nparen = 1;
        let mut k = 0usize;
        while n + k < z.len() {
            match z[n + k] {
                b'(' => nparen += 1,
                b')' => {
                    nparen -= 1;
                    if nparen == 0 {
                        break;
                    }
                }
                _ => {}
            }
            k += 1;
        }
        z.splice(n..n + k, b"?,?,?".iter().copied());
    }
    Some(String::from_utf8_lossy(&z).into_owned())
}
