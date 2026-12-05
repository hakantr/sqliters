//! The `porter` tokenizer of FTS3 (`ext/fts3/fts3_porter.c`): the Porter stemmer.
#![forbid(unsafe_code)]

use std::sync::Arc;

use sqliters_types::Result;

use super::tokenizer::{Token, Tokenizer, TokenizerCursor, TokenizerModule};

pub(crate) struct PorterModule;

struct Porter;

impl TokenizerModule for PorterModule {
    /// `porterCreate` (fts3_porter.c:93)
    fn create(&self, _args: &[String]) -> Result<Arc<dyn Tokenizer>> {
        Ok(Arc::new(Porter))
    }
}

impl Tokenizer for Porter {
    /// `porterOpen` (fts3_porter.c:119)
    fn open(&self, input: &[u8]) -> Result<Box<dyn TokenizerCursor + '_>> {
        Ok(Box::new(PorterCursor { input: input.to_vec(), offset: 0, token: 0 }))
    }
}

struct PorterCursor {
    input: Vec<u8>,
    offset: usize,
    token: i32,
}

/// `porterIdChar` / `isDelim` (fts3_porter.c:593)
fn is_delim(ch: u8) -> bool {
    const PORTER_ID_CHAR: [u8; 80] = [
        1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, //
        0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, //
        1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 1, //
        0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, //
        1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, //
    ];
    ch & 0x80 == 0 && (ch < 0x30 || PORTER_ID_CHAR[(ch - 0x30) as usize] == 0)
}

impl TokenizerCursor for PorterCursor {
    /// `porterNext` (fts3_porter.c:602)
    fn next(&mut self) -> Result<Option<Token>> {
        let n_input = self.input.len();
        while self.offset < n_input {
            while self.offset < n_input && is_delim(self.input[self.offset]) {
                self.offset += 1;
            }
            let start = self.offset;
            while self.offset < n_input && !is_delim(self.input[self.offset]) {
                self.offset += 1;
            }
            if self.offset > start {
                let text = porter_stemmer(&self.input[start..self.offset]);
                let position = self.token;
                self.token += 1;
                return Ok(Some(Token { text, start, end: self.offset, position }));
            }
        }
        Ok(None)
    }
}

/// `cType` (fts3_porter.c:150)
const C_TYPE: [u8; 26] = [0, 1, 1, 1, 0, 1, 1, 1, 0, 1, 1, 1, 1, 1, 0, 1, 1, 1, 1, 1, 0, 1, 1, 1, 2, 1];

/// The reversed word: `zReverse[28]`; reads past the end give 0.
struct Rev([u8; 28]);

impl Rev {
    fn at(&self, i: usize) -> u8 {
        self.0.get(i).copied().unwrap_or(0)
    }
}

/// `isConsonant` (fts3_porter.c:160)
fn is_consonant(r: &Rev, z: usize) -> bool {
    let x = r.at(z);
    if x == 0 {
        return false;
    }
    let j = C_TYPE[(x.wrapping_sub(b'a')) as usize % 26];
    if j < 2 {
        return j == 1;
    }
    r.at(z + 1) == 0 || is_vowel(r, z + 1)
}

/// `isVowel` (fts3_porter.c:168)
fn is_vowel(r: &Rev, z: usize) -> bool {
    let x = r.at(z);
    if x == 0 {
        return false;
    }
    let j = C_TYPE[(x.wrapping_sub(b'a')) as usize % 26];
    if j < 2 {
        return j == 0;
    }
    is_consonant(r, z + 1)
}

/// `m_gt_0` (fts3_porter.c:188)
fn m_gt_0(r: &Rev, mut z: usize) -> bool {
    while is_vowel(r, z) {
        z += 1;
    }
    if r.at(z) == 0 {
        return false;
    }
    while is_consonant(r, z) {
        z += 1;
    }
    r.at(z) != 0
}

/// `m_eq_1` (fts3_porter.c:203)
fn m_eq_1(r: &Rev, mut z: usize) -> bool {
    while is_vowel(r, z) {
        z += 1;
    }
    if r.at(z) == 0 {
        return false;
    }
    while is_consonant(r, z) {
        z += 1;
    }
    if r.at(z) == 0 {
        return false;
    }
    while is_vowel(r, z) {
        z += 1;
    }
    if r.at(z) == 0 {
        return true;
    }
    while is_consonant(r, z) {
        z += 1;
    }
    r.at(z) == 0
}

/// `m_gt_1` (fts3_porter.c:221)
fn m_gt_1(r: &Rev, mut z: usize) -> bool {
    while is_vowel(r, z) {
        z += 1;
    }
    if r.at(z) == 0 {
        return false;
    }
    while is_consonant(r, z) {
        z += 1;
    }
    if r.at(z) == 0 {
        return false;
    }
    while is_vowel(r, z) {
        z += 1;
    }
    if r.at(z) == 0 {
        return false;
    }
    while is_consonant(r, z) {
        z += 1;
    }
    r.at(z) != 0
}

/// `hasVowel` (fts3_porter.c:237)
fn has_vowel(r: &Rev, mut z: usize) -> bool {
    while is_consonant(r, z) {
        z += 1;
    }
    r.at(z) != 0
}

/// `doubleConsonant` (fts3_porter.c:246)
fn double_consonant(r: &Rev, z: usize) -> bool {
    is_consonant(r, z) && r.at(z) == r.at(z + 1)
}

/// `star_oh` (fts3_porter.c:256)
fn star_oh(r: &Rev, z: usize) -> bool {
    is_consonant(r, z)
        && r.at(z) != b'w'
        && r.at(z) != b'x'
        && r.at(z) != b'y'
        && is_vowel(r, z + 1)
        && is_consonant(r, z + 2)
}

type Cond = fn(&Rev, usize) -> bool;

/// `stem` (fts3_porter.c:274)
fn stem(r: &mut Rev, pz: &mut usize, z_from: &str, z_to: &str, cond: Option<Cond>) -> bool {
    let mut z = *pz;
    for c in z_from.bytes() {
        if c != r.at(z) {
            return false;
        }
        z += 1;
    }
    if let Some(f) = cond {
        if !f(r, z) {
            return true;
        }
    }
    for c in z_to.bytes() {
        z -= 1;
        r.0[z] = c;
    }
    *pz = z;
    true
}

/// `copy_stemmer` (fts3_porter.c:295)
fn copy_stemmer(z_in: &[u8]) -> Vec<u8> {
    let n_in = z_in.len();
    let mut out: Vec<u8> = Vec::with_capacity(n_in);
    let mut has_digit = false;
    for &c in z_in {
        if c.is_ascii_uppercase() {
            out.push(c - b'A' + b'a');
        } else {
            if c.is_ascii_digit() {
                has_digit = true;
            }
            out.push(c);
        }
    }
    let mx = if has_digit { 3 } else { 10 };
    if n_in > mx * 2 {
        let tail: Vec<u8> = out[n_in - mx..].to_vec();
        out.truncate(mx);
        out.extend_from_slice(&tail);
    }
    out
}

/// `porter_stemmer` (fts3_porter.c:328)
fn porter_stemmer(z_in: &[u8]) -> Vec<u8> {
    let n_in = z_in.len();
    if n_in < 3 || n_in >= 28 - 7 {
        return copy_stemmer(z_in);
    }
    let mut r = Rev([0; 28]);
    let mut j = 28 - 6;
    for &c in z_in {
        if c.is_ascii_uppercase() {
            r.0[j] = c + b'a' - b'A';
        } else if c.is_ascii_lowercase() {
            r.0[j] = c;
        } else {
            return copy_stemmer(z_in);
        }
        j -= 1;
    }
    for x in r.0[28 - 5..].iter_mut() {
        *x = 0;
    }
    let mut z = j + 1;

    // Step 1a
    if r.at(z) == b's' && !stem(&mut r, &mut z, "sess", "ss", None) && !stem(&mut r, &mut z, "sei", "i", None) && !stem(&mut r, &mut z, "ss", "ss", None) {
        z += 1;
    }

    // Step 1b
    let z2 = z;
    if stem(&mut r, &mut z, "dee", "ee", Some(m_gt_0)) {
        // Do nothing. The work was all in the test
    } else if (stem(&mut r, &mut z, "gni", "", Some(has_vowel)) || stem(&mut r, &mut z, "de", "", Some(has_vowel)))
        && z != z2
    {
        if stem(&mut r, &mut z, "ta", "ate", None)
            || stem(&mut r, &mut z, "lb", "ble", None)
            || stem(&mut r, &mut z, "zi", "ize", None)
        {
            // Do nothing. The work was all in the test
        } else if double_consonant(&r, z) && (r.at(z) != b'l' && r.at(z) != b's' && r.at(z) != b'z') {
            z += 1;
        } else if m_eq_1(&r, z) && star_oh(&r, z) {
            z -= 1;
            r.0[z] = b'e';
        }
    }

    // Step 1c
    if r.at(z) == b'y' && has_vowel(&r, z + 1) {
        r.0[z] = b'i';
    }

    // Step 2
    match r.at(z + 1) {
        b'a' => {
            if !stem(&mut r, &mut z, "lanoita", "ate", Some(m_gt_0)) {
                stem(&mut r, &mut z, "lanoit", "tion", Some(m_gt_0));
            }
        }
        b'c' => {
            if !stem(&mut r, &mut z, "icne", "ence", Some(m_gt_0)) {
                stem(&mut r, &mut z, "icna", "ance", Some(m_gt_0));
            }
        }
        b'e' => {
            stem(&mut r, &mut z, "rezi", "ize", Some(m_gt_0));
        }
        b'g' => {
            stem(&mut r, &mut z, "igol", "log", Some(m_gt_0));
        }
        b'l' => {
            if !stem(&mut r, &mut z, "ilb", "ble", Some(m_gt_0))
                && !stem(&mut r, &mut z, "illa", "al", Some(m_gt_0))
                && !stem(&mut r, &mut z, "iltne", "ent", Some(m_gt_0))
                && !stem(&mut r, &mut z, "ile", "e", Some(m_gt_0))
            {
                stem(&mut r, &mut z, "ilsuo", "ous", Some(m_gt_0));
            }
        }
        b'o' => {
            if !stem(&mut r, &mut z, "noitazi", "ize", Some(m_gt_0))
                && !stem(&mut r, &mut z, "noita", "ate", Some(m_gt_0))
            {
                stem(&mut r, &mut z, "rota", "ate", Some(m_gt_0));
            }
        }
        b's' => {
            if !stem(&mut r, &mut z, "msila", "al", Some(m_gt_0))
                && !stem(&mut r, &mut z, "ssenevi", "ive", Some(m_gt_0))
                && !stem(&mut r, &mut z, "ssenluf", "ful", Some(m_gt_0))
            {
                stem(&mut r, &mut z, "ssensuo", "ous", Some(m_gt_0));
            }
        }
        b't' => {
            if !stem(&mut r, &mut z, "itila", "al", Some(m_gt_0))
                && !stem(&mut r, &mut z, "itivi", "ive", Some(m_gt_0))
            {
                stem(&mut r, &mut z, "itilib", "ble", Some(m_gt_0));
            }
        }
        _ => {}
    }

    // Step 3
    match r.at(z) {
        b'e' => {
            if !stem(&mut r, &mut z, "etaci", "ic", Some(m_gt_0)) && !stem(&mut r, &mut z, "evita", "", Some(m_gt_0)) {
                stem(&mut r, &mut z, "ezila", "al", Some(m_gt_0));
            }
        }
        b'i' => {
            stem(&mut r, &mut z, "itici", "ic", Some(m_gt_0));
        }
        b'l' => {
            if !stem(&mut r, &mut z, "laci", "ic", Some(m_gt_0)) {
                stem(&mut r, &mut z, "luf", "", Some(m_gt_0));
            }
        }
        b's' => {
            stem(&mut r, &mut z, "ssen", "", Some(m_gt_0));
        }
        _ => {}
    }

    // Step 4
    match r.at(z + 1) {
        b'a' => {
            if r.at(z) == b'l' && m_gt_1(&r, z + 2) {
                z += 2;
            }
        }
        b'c' => {
            if r.at(z) == b'e' && r.at(z + 2) == b'n' && (r.at(z + 3) == b'a' || r.at(z + 3) == b'e') && m_gt_1(&r, z + 4) {
                z += 4;
            }
        }
        b'e' => {
            if r.at(z) == b'r' && m_gt_1(&r, z + 2) {
                z += 2;
            }
        }
        b'i' => {
            if r.at(z) == b'c' && m_gt_1(&r, z + 2) {
                z += 2;
            }
        }
        b'l' => {
            if r.at(z) == b'e' && r.at(z + 2) == b'b' && (r.at(z + 3) == b'a' || r.at(z + 3) == b'i') && m_gt_1(&r, z + 4) {
                z += 4;
            }
        }
        b'n' => {
            if r.at(z) == b't' {
                if r.at(z + 2) == b'a' {
                    if m_gt_1(&r, z + 3) {
                        z += 3;
                    }
                } else if r.at(z + 2) == b'e'
                    && !stem(&mut r, &mut z, "tneme", "", Some(m_gt_1))
                    && !stem(&mut r, &mut z, "tnem", "", Some(m_gt_1))
                {
                    stem(&mut r, &mut z, "tne", "", Some(m_gt_1));
                }
            }
        }
        b'o' => {
            if r.at(z) == b'u' {
                if m_gt_1(&r, z + 2) {
                    z += 2;
                }
            } else if r.at(z + 3) == b's' || r.at(z + 3) == b't' {
                stem(&mut r, &mut z, "noi", "", Some(m_gt_1));
            }
        }
        b's' => {
            if r.at(z) == b'm' && r.at(z + 2) == b'i' && m_gt_1(&r, z + 3) {
                z += 3;
            }
        }
        b't' => {
            if !stem(&mut r, &mut z, "eta", "", Some(m_gt_1)) {
                stem(&mut r, &mut z, "iti", "", Some(m_gt_1));
            }
        }
        b'u' => {
            if r.at(z) == b's' && r.at(z + 2) == b'o' && m_gt_1(&r, z + 3) {
                z += 3;
            }
        }
        b'v' | b'z' => {
            if r.at(z) == b'e' && r.at(z + 2) == b'i' && m_gt_1(&r, z + 3) {
                z += 3;
            }
        }
        _ => {}
    }

    // Step 5a
    if r.at(z) == b'e' {
        if m_gt_1(&r, z + 1) {
            z += 1;
        } else if m_eq_1(&r, z + 1) && !star_oh(&r, z + 1) {
            z += 1;
        }
    }

    // Step 5b
    if m_gt_1(&r, z) && r.at(z) == b'l' && r.at(z + 1) == b'l' {
        z += 1;
    }

    // z[] is now the stemmed word in reverse order.
    let mut out: Vec<u8> = Vec::new();
    while r.at(z) != 0 {
        out.push(r.at(z));
        z += 1;
    }
    out.reverse();
    out
}
