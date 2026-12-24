//! Helpers shared by the shell: error context, statement classification.

/// `shell_error_context()`: the two extra lines of a parse error that show the SQL around the
/// error offset with a caret, or nothing when the core reported no offset.
pub fn shell_error_context(sql: &str, offset: Option<usize>) -> String {
    let Some(mut off) = offset else {
        return String::new();
    };
    // (The C shell joins the input lines with '\n' and has no newline after the last one.)
    let sql = sql.trim_end_matches(['\r', '\n']);
    let bytes = sql.as_bytes();
    if off >= bytes.len() {
        return String::new();
    }
    let mut start = 0usize;
    while off > 50 {
        off -= 1;
        start += 1;
        while start < bytes.len() && (bytes[start] & 0xc0) == 0x80 {
            start += 1;
            off = off.saturating_sub(1);
        }
    }
    let rest = &bytes[start..];
    let mut len = rest.len();
    if len > 78 {
        len = 78;
        while len > 0 && (rest[len] & 0xc0) == 0x80 {
            len -= 1;
        }
    }
    let code: Vec<u8> = rest[..len]
        .iter()
        .map(|&c| {
            if c.is_ascii_whitespace() || c == 0x0b {
                b' '
            } else {
                c
            }
        })
        .collect();
    let code = String::from_utf8_lossy(&code);
    if off < 25 {
        format!("\n  {code}\n  {:off$}^--- error here", "")
    } else {
        format!("\n  {code}\n  {:w$}error here ---^", "", w = off - 14)
    }
}

/// Where the C library would report the error offset (`sqlite3_error_offset`) for the
/// messages that name a token, when the core reported none. The core does not record the
/// position of the offending identifier for these, so the first matching token of the
/// statement is taken: the first use of the column / function, or the name in a CREATE
/// statement. `None` for every other message (C has no offset for those either, e.g. "no such
/// table").
pub fn guess_error_offset(sql: &str, msg: &str) -> Option<usize> {
    use sqliters::syntax::{TokenKind, dequote, tokenize};
    enum Want<'m> {
        /// A (possibly qualified) column name.
        Column(&'m str),
        /// A function name followed by `(`.
        Function(&'m str),
        /// The object name of a CREATE statement.
        Created(&'m str),
    }
    let want = if let Some(rest) = msg.strip_prefix("no such column: ") {
        let name = rest.split(" - should this be").next().unwrap_or(rest);
        Want::Column(name.trim_matches('"'))
    } else if let Some(rest) = msg.strip_prefix("ambiguous column name: ") {
        Want::Column(rest)
    } else if let Some(rest) = msg.strip_prefix("no such function: ") {
        Want::Function(rest)
    } else if let Some(rest) = msg
        .strip_prefix("wrong number of arguments to function ")
        .or_else(|| msg.strip_prefix("misuse of aggregate function "))
        .or_else(|| msg.strip_prefix("misuse of window function "))
        .or_else(|| msg.strip_prefix("misuse of aggregate: "))
    {
        Want::Function(rest.strip_suffix("()")?)
    } else {
        let rest = msg.strip_suffix(" already exists")?;
        let name = rest
            .strip_prefix("table ")
            // (not "index %s already exists": build.c:4168 formats the name with %s, so C
            // records no error offset)
            .or_else(|| rest.strip_prefix("view "))
            .or_else(|| rest.strip_prefix("trigger "))?;
        Want::Created(name)
    };
    let mut tokens = tokenize(sql).ok()?;
    // Only the statement that failed (the text starts with it).
    if let Some(semi) = tokens.iter().position(|t| t.kind == TokenKind::Semi) {
        tokens.truncate(semi);
    }
    let is_name = |i: usize, name: &str| -> bool {
        tokens.get(i).is_some_and(|t| {
            (t.kind == TokenKind::Id
                || t.kind == TokenKind::QuotedId
                || (t.kind != TokenKind::StringLiteral
                    && t.text
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    && !t.text.is_empty()
                    && !t.text.as_bytes()[0].is_ascii_digit()))
                && dequote(t.text).eq_ignore_ascii_case(name)
        })
    };
    match want {
        Want::Function(name) => (0..tokens.len())
            .find(|&i| {
                is_name(i, name) && tokens.get(i + 1).is_some_and(|t| t.kind == TokenKind::Lp)
            })
            .map(|i| tokens[i].offset),
        Want::Created(name) => (0..tokens.len())
            .find(|&i| is_name(i, name))
            .map(|i| tokens[i].offset),
        Want::Column(full) => {
            let parts: Vec<&str> = full.split('.').collect();
            (0..tokens.len())
                .find(|&i| {
                    parts.iter().enumerate().all(|(k, p)| {
                        is_name(i + 2 * k, p)
                            && (k == 0
                                || tokens
                                    .get(i + 2 * k - 1)
                                    .is_some_and(|t| t.kind == TokenKind::Dot))
                    }) && !tokens
                        .get(i + 2 * parts.len() - 1)
                        .is_some_and(|t| t.kind == TokenKind::Lp)
                })
                .map(|i| tokens[i].offset)
        }
    }
}

/// English ordinal as printf's `%r` renders it (1st, 2nd, 3rd, 4th, 11th ...).
pub fn ordinal(n: usize) -> String {
    let x = n % 10;
    let suffix = if x >= 4 || (n / 10) % 10 == 1 {
        "th"
    } else {
        ["th", "st", "nd", "rd"][x]
    };
    format!("{n}{suffix}")
}

/// `sqlite3_keyword_check()`.
pub use sqliters::core::qrf::keyword_check;

