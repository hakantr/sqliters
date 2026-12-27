//! Opt-in pure-`std` Unicode case folding, collation, and `LIKE` support (`x-unicode`, K-4 / G-07).
//!
//! Compiled only when the default-off `x-unicode` Cargo feature is enabled.
#![forbid(unsafe_code)]

use std::cmp::Ordering;

/// Push default locale-independent Unicode case folding of `c` into `out`.
#[inline]
fn push_folded_char(c: char, out: &mut Vec<char>) {
    match c {
        'ß' | 'ẞ' => {
            out.push('s');
            out.push('s');
        }
        'ς' => out.push('σ'),
        other => out.extend(other.to_lowercase()),
    }
}

/// Unicode uppercase conversion (`unicode_upper(x)`).
pub fn unicode_upper(s: &str) -> String {
    s.to_uppercase()
}

/// Unicode lowercase conversion (`unicode_lower(x)`).
pub fn unicode_lower(s: &str) -> String {
    s.to_lowercase()
}

/// Locale-independent Unicode case folding (`unicode_fold(x)`).
pub fn unicode_fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            'ß' | 'ẞ' => out.push_str("ss"),
            'ς' => out.push('σ'),
            other => {
                for lc in other.to_lowercase() {
                    out.push(lc);
                }
            }
        }
    }
    out
}

/// Collation comparator for `UNICODE_NOCASE`.
///
/// Compares valid UTF-8 strings by Unicode case-folded scalar values; falls back to raw byte
/// ordering if either input is not valid UTF-8.
pub fn unicode_nocase_cmp(a: &[u8], b: &[u8]) -> Ordering {
    let (Ok(sa), Ok(sb)) = (std::str::from_utf8(a), std::str::from_utf8(b)) else {
        return a.cmp(b);
    };
    let mut fa = Vec::with_capacity(sa.len());
    for c in sa.chars() {
        push_folded_char(c, &mut fa);
    }
    let mut fb = Vec::with_capacity(sb.len());
    for c in sb.chars() {
        push_folded_char(c, &mut fb);
    }
    fa.cmp(&fb)
}

#[derive(Debug)]
enum LikeTok {
    Percent,
    Underscore,
    Lit(Vec<char>),
}

/// Unicode case-insensitive SQL `LIKE` comparison (`PRAGMA x_unicode_like = ON`).
///
/// Supports `%`, `_`, and an optional single-character `ESCAPE` code point (`escape == 0` for
/// none). Inputs are truncated at the first NUL byte to match SQLite's C-string semantics.
pub fn like_compare_unicode(pat: &[u8], txt: &[u8], escape: u32) -> bool {
    let pat = match pat.iter().position(|&b| b == 0) {
        Some(i) => &pat[..i],
        None => pat,
    };
    let txt = match txt.iter().position(|&b| b == 0) {
        Some(i) => &txt[..i],
        None => txt,
    };
    let pat_str = String::from_utf8_lossy(pat);
    let txt_str = String::from_utf8_lossy(txt);
    let esc_char = if escape != 0 { char::from_u32(escape) } else { None };

    // Parse pattern into tokens (collapsing consecutive `%`).
    let mut toks: Vec<LikeTok> = Vec::new();
    let mut pat_chars = pat_str.chars();
    while let Some(c) = pat_chars.next() {
        if esc_char == Some(c) {
            let Some(next) = pat_chars.next() else {
                // SQLite LIKE: a trailing escape character matches nothing (or literal at end).
                return false;
            };
            let mut folded = Vec::with_capacity(2);
            push_folded_char(next, &mut folded);
            toks.push(LikeTok::Lit(folded));
        } else if c == '%' {
            if !matches!(toks.last(), Some(LikeTok::Percent)) {
                toks.push(LikeTok::Percent);
            }
        } else if c == '_' {
            toks.push(LikeTok::Underscore);
        } else {
            let mut folded = Vec::with_capacity(2);
            push_folded_char(c, &mut folded);
            toks.push(LikeTok::Lit(folded));
        }
    }

    // Fold text into per-input-char folded slices so `_` matches exactly one original Unicode
    // scalar value even when a character folds to multiple chars (e.g. `ß` -> `ss`).
    let mut txt_folded: Vec<char> = Vec::with_capacity(txt_str.len());
    let mut char_boundaries: Vec<usize> = Vec::with_capacity(txt_str.len() + 1);
    for c in txt_str.chars() {
        char_boundaries.push(txt_folded.len());
        push_folded_char(c, &mut txt_folded);
    }
    char_boundaries.push(txt_folded.len());

    // Iterative backtracking matcher over (token_index, char_offset_in_txt_folded).
    let mut pi = 0usize;
    let mut ti = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < txt_folded.len() {
        if pi < toks.len() {
            match &toks[pi] {
                LikeTok::Percent => {
                    star_pi = Some(pi);
                    star_ti = ti;
                    pi += 1;
                    continue;
                }
                LikeTok::Underscore => {
                    // Advance by one original character (if aligned) or one folded char.
                    if let Ok(idx) = char_boundaries.binary_search(&ti) {
                        ti = char_boundaries[idx + 1];
                    } else {
                        ti += 1;
                    }
                    pi += 1;
                    continue;
                }
                LikeTok::Lit(seq) => {
                    if ti + seq.len() <= txt_folded.len()
                        && txt_folded[ti..ti + seq.len()] == seq[..]
                    {
                        ti += seq.len();
                        pi += 1;
                        continue;
                    }
                }
            }
        }
        if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp + 1;
        } else {
            return false;
        }
    }

    while pi < toks.len() && matches!(toks[pi], LikeTok::Percent) {
        pi += 1;
    }
    pi == toks.len()
}
