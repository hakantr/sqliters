//! SQLite shell collation of ext/misc/uint.c (3.54.1); decimal.c is sqliters_core::misc_ext::decimal.
use std::cmp::Ordering;

/// uint.c:41–85: digit runs have arbitrary precision; leading zeros do not count.
pub(crate) fn uint(left: &str, right: &str) -> Ordering {
    let (a, b) = (left.as_bytes(), right.as_bytes());
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        let x = a[i].cmp(&b[j]);
        if a[i].is_ascii_digit() {
            if !b[j].is_ascii_digit() {
                return x;
            }
            while i < a.len() && a[i] == b'0' {
                i += 1;
            }
            while j < b.len() && b[j] == b'0' {
                j += 1;
            }
            let mut k = 0;
            while i + k < a.len()
                && a[i + k].is_ascii_digit()
                && j + k < b.len()
                && b[j + k].is_ascii_digit()
            {
                k += 1;
            }
            if i + k < a.len() && a[i + k].is_ascii_digit() {
                return Ordering::Greater;
            }
            if j + k < b.len() && b[j + k].is_ascii_digit() {
                return Ordering::Less;
            }
            let x = a[i..i + k].cmp(&b[j..j + k]);
            if x != Ordering::Equal {
                return x;
            }
            i += k;
            j += k;
        } else if x != Ordering::Equal {
            return x;
        } else {
            i += 1;
            j += 1;
        }
    }
    (a.len() - i).cmp(&(b.len() - j))
}
