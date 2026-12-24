//! Pure safe-Rust RFC 1951 raw DEFLATE / INFLATE and IEEE CRC-32 implementation for `ext/misc/zipfile.c`.
//!
//! Uses only `std` (`#![forbid(unsafe_code)]` workspace-wide) and integrates with
//! `sqliters_types::membudget` for OOM fault-simulation parity.

use sqliters_types::membudget::{self, Kind, MemGuard};

/// IEEE 802.3 CRC-32 (`0xEDB88320`), matching zlib's `crc32(init, data, len)`.
#[optimize(speed)]
pub(crate) fn crc32(init: u32, data: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut t = [0u32; 256];
        let mut i = 0usize;
        while i < 256 {
            let mut c = i as u32;
            let mut k = 0;
            while k < 8 {
                if c & 1 != 0 {
                    c = 0xEDB8_8320 ^ (c >> 1);
                } else {
                    c >>= 1;
                }
                k += 1;
            }
            t[i] = c;
            i += 1;
        }
        t
    };

    let mut crc = !init;
    for &b in data {
        crc = TABLE[((crc ^ u32::from(b)) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

/// zlib-compatible error codes returned by `raw_inflate` / `raw_deflate`.
pub(crate) const Z_OK: i32 = 0;
pub(crate) const Z_DATA_ERROR: i32 = -3;
pub(crate) const Z_BUF_ERROR: i32 = -5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InflateError {
    NoMem,
    /// Matches zlib's `inflate(&str, Z_NO_FLUSH)` non-`Z_STREAM_END` return code
    /// (`Z_OK = 0` when output exceeds `expected_out`, `Z_DATA_ERROR = -3`, `Z_BUF_ERROR = -5`).
    Zlib(i32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeflateError {
    NoMem,
}

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];

const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

const CL_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

const MAX_BITS: usize = 15;

fn try_alloc_vec<T>(cap: usize) -> Result<(Vec<T>, MemGuard), ()> {
    let bytes = cap.checked_mul(std::mem::size_of::<T>()).ok_or(())?;
    let guard = membudget::charge(bytes, Kind::Heap).map_err(|_| ())?;
    let mut v = Vec::new();
    v.try_reserve_exact(cap).map_err(|_| ())?;
    Ok((v, guard))
}

// ============================================================================
// RFC 1951 Raw Inflate
// ============================================================================

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    bit_buf: u64,
    bit_cnt: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            bit_buf: 0,
            bit_cnt: 0,
        }
    }

    #[inline]
    fn ensure(&mut self, n: u32) -> Result<(), InflateError> {
        while self.bit_cnt < n {
            if self.pos >= self.data.len() {
                return Err(InflateError::Zlib(Z_BUF_ERROR));
            }
            self.bit_buf |= u64::from(self.data[self.pos]) << self.bit_cnt;
            self.pos += 1;
            self.bit_cnt += 8;
        }
        Ok(())
    }

    #[inline]
    fn read_bits(&mut self, n: u32) -> Result<u32, InflateError> {
        if n == 0 {
            return Ok(0);
        }
        self.ensure(n)?;
        let val = (self.bit_buf & ((1u64 << n) - 1)) as u32;
        self.bit_buf >>= n;
        self.bit_cnt -= n;
        Ok(val)
    }

    fn align_byte(&mut self) {
        let drop = self.bit_cnt & 7;
        self.bit_buf >>= drop;
        self.bit_cnt -= drop;
    }

    /// Exact byte offset in `self.data` after byte-aligning the current bit position.
    fn byte_pos(&mut self) -> usize {
        self.align_byte();
        self.pos - (self.bit_cnt / 8) as usize
    }

    fn read_aligned_u16(&mut self) -> Result<u16, InflateError> {
        self.align_byte();
        let lo = self.read_bits(8)? as u16;
        let hi = self.read_bits(8)? as u16;
        Ok(lo | (hi << 8))
    }

    fn read_aligned_bytes(&mut self, dst: &mut Vec<u8>, len: usize, max_out: usize) -> Result<(), InflateError> {
        self.align_byte();
        let avail_out = max_out.saturating_sub(dst.len());
        let to_copy = len.min(avail_out);
        for _ in 0..to_copy {
            let b = self.read_bits(8)? as u8;
            dst.push(b);
        }
        if len > avail_out {
            // Output buffer filled before completing stored block -> Z_OK (0) just like zlib.
            return Err(InflateError::Zlib(Z_OK));
        }
        Ok(())
    }
}

struct HuffDec {
    count: [u16; MAX_BITS + 1],
    first_code: [i32; MAX_BITS + 1],
    first_sym: [u16; MAX_BITS + 1],
    symbols: Vec<u16>,
    max_len: usize,
}

impl HuffDec {
    fn from_lengths(lengths: &[u8], allow_empty_or_single: bool) -> Result<Self, InflateError> {
        let mut count = [0u16; MAX_BITS + 1];
        let mut max_len = 0usize;
        for &l in lengths {
            let lu = usize::from(l);
            if lu > MAX_BITS {
                return Err(InflateError::Zlib(Z_DATA_ERROR));
            }
            if lu > 0 {
                count[lu] += 1;
                if lu > max_len {
                    max_len = lu;
                }
            }
        }
        if max_len == 0 {
            if allow_empty_or_single {
                return Ok(Self {
                    count,
                    first_code: [0; MAX_BITS + 1],
                    first_sym: [0; MAX_BITS + 1],
                    symbols: Vec::new(),
                    max_len: 0,
                });
            }
            return Err(InflateError::Zlib(Z_DATA_ERROR));
        }

        // Check for oversubscribed / incomplete canonical tree (RFC 1951 §3.2.2).
        let mut left: i32 = 1;
        for &cnt in &count[1..=MAX_BITS] {
            left <<= 1;
            left -= i32::from(cnt);
            if left < 0 {
                return Err(InflateError::Zlib(Z_DATA_ERROR));
            }
        }
        if left > 0 && !(allow_empty_or_single && (max_len == 1 && count[1] == 1)) {
            return Err(InflateError::Zlib(Z_DATA_ERROR));
        }

        let mut first_code = [0i32; MAX_BITS + 1];
        let mut first_sym = [0u16; MAX_BITS + 1];
        let mut offs = [0u16; MAX_BITS + 1];
        let mut code = 0i32;
        let mut sym_idx = 0u16;
        for bits in 1..=MAX_BITS {
            code <<= 1;
            first_code[bits] = code;
            first_sym[bits] = sym_idx;
            offs[bits] = sym_idx;
            code += i32::from(count[bits]);
            sym_idx += count[bits];
        }

        let mut symbols = vec![0u16; usize::from(sym_idx)];
        for (sym, &l) in lengths.iter().enumerate() {
            let lu = usize::from(l);
            if lu > 0 {
                let idx = usize::from(offs[lu]);
                symbols[idx] = sym as u16;
                offs[lu] += 1;
            }
        }

        Ok(Self {
            count,
            first_code,
            first_sym,
            symbols,
            max_len,
        })
    }

    #[inline]
    fn decode(&self, r: &mut BitReader<'_>) -> Result<u16, InflateError> {
        if self.max_len == 0 {
            return Err(InflateError::Zlib(Z_DATA_ERROR));
        }
        let mut code = 0i32;
        for len in 1..=self.max_len {
            let bit = r.read_bits(1)? as i32;
            code = (code << 1) | bit;
            let diff = code - self.first_code[len];
            if diff >= 0 && diff < i32::from(self.count[len]) {
                return Ok(self.symbols[usize::from(self.first_sym[len]) + diff as usize]);
            }
        }
        Err(InflateError::Zlib(Z_DATA_ERROR))
    }
}

fn fixed_huffman_tables() -> (HuffDec, HuffDec) {
    let mut ll = [0u8; 288];
    for b in &mut ll[0..=143] {
        *b = 8;
    }
    for b in &mut ll[144..=255] {
        *b = 9;
    }
    for b in &mut ll[256..=279] {
        *b = 7;
    }
    for b in &mut ll[280..=287] {
        *b = 8;
    }
    let dist = [5u8; 32];
    (
        HuffDec::from_lengths(&ll, false).expect("valid fixed litlen"),
        HuffDec::from_lengths(&dist, false).expect("valid fixed dist"),
    )
}

fn read_dynamic_tables(r: &mut BitReader<'_>) -> Result<(HuffDec, HuffDec), InflateError> {
    let hlit = r.read_bits(5)? as usize + 257;
    let hdist = r.read_bits(5)? as usize + 1;
    let hclen = r.read_bits(4)? as usize + 4;
    if hlit > 286 || hdist > 30 {
        return Err(InflateError::Zlib(Z_DATA_ERROR));
    }

    let mut cl_lens = [0u8; 19];
    for i in 0..hclen {
        cl_lens[CL_ORDER[i]] = r.read_bits(3)? as u8;
    }
    let cl_dec = HuffDec::from_lengths(&cl_lens, false)?;

    let total = hlit + hdist;
    let mut lens = vec![0u8; total];
    let mut i = 0usize;
    while i < total {
        let sym = cl_dec.decode(r)?;
        match sym {
            0..=15 => {
                lens[i] = sym as u8;
                i += 1;
            }
            16 => {
                if i == 0 {
                    return Err(InflateError::Zlib(Z_DATA_ERROR));
                }
                let repeat = r.read_bits(2)? as usize + 3;
                let prev = lens[i - 1];
                if i + repeat > total {
                    return Err(InflateError::Zlib(Z_DATA_ERROR));
                }
                for _ in 0..repeat {
                    lens[i] = prev;
                    i += 1;
                }
            }
            17 => {
                let repeat = r.read_bits(3)? as usize + 3;
                if i + repeat > total {
                    return Err(InflateError::Zlib(Z_DATA_ERROR));
                }
                i += repeat;
            }
            18 => {
                let repeat = r.read_bits(7)? as usize + 11;
                if i + repeat > total {
                    return Err(InflateError::Zlib(Z_DATA_ERROR));
                }
                i += repeat;
            }
            _ => return Err(InflateError::Zlib(Z_DATA_ERROR)),
        }
    }

    // Symbol 256 (EOB) must have a non-zero code length.
    if lens[256] == 0 {
        return Err(InflateError::Zlib(Z_DATA_ERROR));
    }

    let ll_dec = HuffDec::from_lengths(&lens[..hlit], false)?;
    let dist_dec = HuffDec::from_lengths(&lens[hlit..total], true)?;
    Ok((ll_dec, dist_dec))
}

/// Decompresses a raw RFC 1951 DEFLATE stream (`inflateInit2(&str, -15)`).
///
/// Mirrors `zipfileInflate()` (`zipfile.c:983-1019`): allocates `expected_out` bytes under
/// `membudget` and returns `InflateError::Zlib(0)` (`Z_OK`) if output exceeds `expected_out`
/// before `Z_STREAM_END` (`zipfile2-4.1`).
pub(crate) fn raw_inflate(input: &[u8], expected_out: usize) -> Result<Vec<u8>, InflateError> {
    raw_inflate_with_pos(input, expected_out).map(|(out, _)| out)
}

fn raw_inflate_with_pos(
    input: &[u8],
    expected_out: usize,
) -> Result<(Vec<u8>, usize), InflateError> {
    let (mut out, _guard) = try_alloc_vec::<u8>(expected_out).map_err(|()| InflateError::NoMem)?;
    let mut r = BitReader::new(input);

    loop {
        let bfinal = r.read_bits(1)?;
        let btype = r.read_bits(2)?;
        match btype {
            0 => {
                let len = r.read_aligned_u16()?;
                let nlen = r.read_aligned_u16()?;
                if len != !nlen {
                    return Err(InflateError::Zlib(Z_DATA_ERROR));
                }
                r.read_aligned_bytes(&mut out, usize::from(len), expected_out)?;
            }
            1 | 2 => {
                let (ll_dec, dist_dec) = if btype == 1 {
                    fixed_huffman_tables()
                } else {
                    read_dynamic_tables(&mut r)?
                };
                loop {
                    let sym = ll_dec.decode(&mut r)?;
                    if sym < 256 {
                        if out.len() >= expected_out {
                            return Err(InflateError::Zlib(Z_OK));
                        }
                        out.push(sym as u8);
                    } else if sym == 256 {
                        break;
                    } else {
                        let len_idx = usize::from(sym) - 257;
                        if len_idx >= LEN_BASE.len() {
                            return Err(InflateError::Zlib(Z_DATA_ERROR));
                        }
                        let length = usize::from(LEN_BASE[len_idx])
                            + r.read_bits(u32::from(LEN_EXTRA[len_idx]))? as usize;

                        let dist_sym = usize::from(dist_dec.decode(&mut r)?);
                        if dist_sym >= DIST_BASE.len() {
                            return Err(InflateError::Zlib(Z_DATA_ERROR));
                        }
                        let distance = usize::from(DIST_BASE[dist_sym])
                            + r.read_bits(u32::from(DIST_EXTRA[dist_sym]))? as usize;
                        if distance == 0 || distance > out.len() {
                            return Err(InflateError::Zlib(Z_DATA_ERROR));
                        }
                        if out.len() + length > expected_out {
                            return Err(InflateError::Zlib(Z_OK));
                        }
                        for _ in 0..length {
                            let b = out[out.len() - distance];
                            out.push(b);
                        }
                    }
                }
            }
            _ => return Err(InflateError::Zlib(Z_DATA_ERROR)),
        }
        if bfinal != 0 {
            break;
        }
    }

    let consumed = r.byte_pos();
    Ok((out, consumed))
}

// ============================================================================
// RFC 1951 Raw Deflate (Stored + Fixed Huffman + Dynamic Huffman + LZ77)
// ============================================================================

struct BitWriter {
    out: Vec<u8>,
    bit_buf: u64,
    bit_cnt: u32,
}

impl BitWriter {
    fn with_vec(out: Vec<u8>) -> Self {
        Self {
            out,
            bit_buf: 0,
            bit_cnt: 0,
        }
    }

    #[inline]
    fn write_bits(&mut self, val: u32, n: u32) {
        if n == 0 {
            return;
        }
        self.bit_buf |= u64::from(val) << self.bit_cnt;
        self.bit_cnt += n;
        while self.bit_cnt >= 8 {
            self.out.push((self.bit_buf & 0xFF) as u8);
            self.bit_buf >>= 8;
            self.bit_cnt -= 8;
        }
    }

    /// Writes a canonical Huffman code MSB-first (reversed into the LSB-first DEFLATE stream).
    #[inline]
    fn write_huff(&mut self, code: u16, len: u8) {
        let rev = u32::from(code.reverse_bits() >> (16 - u32::from(len)));
        self.write_bits(rev, u32::from(len));
    }

    fn align_byte(&mut self) {
        if self.bit_cnt > 0 {
            self.out.push((self.bit_buf & 0xFF) as u8);
            self.bit_buf = 0;
            self.bit_cnt = 0;
        }
    }

    fn finish(mut self) -> Vec<u8> {
        self.align_byte();
        self.out
    }
}

#[derive(Clone, Copy)]
enum Token {
    Lit(u8),
    Match { len: u16, dist: u16 },
}

fn len_code_and_extra(len: u16) -> (usize, u32, u32) {
    debug_assert!((3..=258).contains(&len));
    if len == 258 {
        return (285, 0, 0);
    }
    for i in (0..28).rev() {
        if len >= LEN_BASE[i] {
            return (257 + i, u32::from(len - LEN_BASE[i]), u32::from(LEN_EXTRA[i]));
        }
    }
    (257, 0, 0)
}

fn dist_code_and_extra(dist: u16) -> (usize, u32, u32) {
    debug_assert!((1..=32768).contains(&dist));
    for i in (0..30).rev() {
        if dist >= DIST_BASE[i] {
            return (i, u32::from(dist - DIST_BASE[i]), u32::from(DIST_EXTRA[i]));
        }
    }
    (0, 0, 0)
}

/// Builds length-limited canonical Huffman code lengths (`<= max_bits`) from symbol frequencies.
fn build_huffman_lengths(freqs: &[u32], max_bits: u8) -> Vec<u8> {
    let n = freqs.len();
    let mut lengths = vec![0u8; n];
    let active: Vec<usize> = (0..n).filter(|&i| freqs[i] > 0).collect();
    if active.is_empty() {
        return lengths;
    }
    if active.len() == 1 {
        lengths[active[0]] = 1;
        return lengths;
    }

    // Binary Huffman tree using a simple min-selection over <= 286 nodes.
    // Nodes 0..active.len() are leaves; internal nodes are appended after.
    #[derive(Clone, Copy)]
    struct Node {
        weight: u64,
        parent: usize,
        depth: u8,
        alive: bool,
    }
    let leaf_cnt = active.len();
    let mut nodes: Vec<Node> = Vec::with_capacity(leaf_cnt * 2);
    for &sym in &active {
        nodes.push(Node {
            weight: u64::from(freqs[sym]),
            parent: usize::MAX,
            depth: 0,
            alive: true,
        });
    }

    for _ in 0..(leaf_cnt - 1) {
        let mut m1 = usize::MAX;
        let mut m2 = usize::MAX;
        for (idx, nd) in nodes.iter().enumerate() {
            if !nd.alive {
                continue;
            }
            if m1 == usize::MAX || nd.weight < nodes[m1].weight {
                m2 = m1;
                m1 = idx;
            } else if m2 == usize::MAX || nd.weight < nodes[m2].weight {
                m2 = idx;
            }
        }
        let parent_idx = nodes.len();
        nodes[m1].alive = false;
        nodes[m2].alive = false;
        nodes[m1].parent = parent_idx;
        nodes[m2].parent = parent_idx;
        let combined = nodes[m1].weight + nodes[m2].weight;
        nodes.push(Node {
            weight: combined,
            parent: usize::MAX,
            depth: 0,
            alive: true,
        });
    }

    // Compute depths top-down from root.
    for i in (0..nodes.len() - 1).rev() {
        let p = nodes[i].parent;
        nodes[i].depth = nodes[p].depth.saturating_add(1);
    }

    let mut overflow = false;
    for (idx, &sym) in active.iter().enumerate() {
        let d = nodes[idx].depth;
        if d > max_bits {
            lengths[sym] = max_bits;
            overflow = true;
        } else {
            lengths[sym] = d;
        }
    }

    if overflow {
        // Restore Kraft equality `sum(2^(max_bits - len)) == 2^max_bits`.
        let target: i64 = 1i64 << max_bits;
        let kraft = |lens: &[u8]| -> i64 {
            let mut s = 0i64;
            for &sym in &active {
                s += 1i64 << (max_bits - lens[sym]);
            }
            s
        };
        while kraft(&lengths) > target {
            // Lengthen the deepest symbol that still has len < max_bits.
            let mut best = usize::MAX;
            for &sym in &active {
                if lengths[sym] < max_bits
                    && (best == usize::MAX || lengths[sym] > lengths[best])
                {
                    best = sym;
                }
            }
            if best == usize::MAX {
                break;
            }
            lengths[best] += 1;
        }
        while kraft(&lengths) < target {
            // Shorten the shallowest symbol that fits without overshooting target.
            let rem = target - kraft(&lengths);
            let mut best = usize::MAX;
            for &sym in &active {
                if lengths[sym] > 1 {
                    let gain = 1i64 << (max_bits - lengths[sym]);
                    if gain <= rem && (best == usize::MAX || lengths[sym] < lengths[best]) {
                        best = sym;
                    }
                }
            }
            if best == usize::MAX {
                break;
            }
            lengths[best] -= 1;
        }
    }

    lengths
}

fn canonical_codes(lengths: &[u8]) -> Vec<u16> {
    let mut bl_count = [0u16; MAX_BITS + 1];
    for &l in lengths {
        if l > 0 {
            bl_count[usize::from(l)] += 1;
        }
    }
    let mut next_code = [0u16; MAX_BITS + 1];
    let mut code = 0u16;
    for bits in 1..=MAX_BITS {
        code = (code + bl_count[bits - 1]) << 1;
        next_code[bits] = code;
    }
    let mut codes = vec![0u16; lengths.len()];
    for (i, &l) in lengths.iter().enumerate() {
        if l > 0 {
            codes[i] = next_code[usize::from(l)];
            next_code[usize::from(l)] += 1;
        }
    }
    codes
}

fn fixed_encode_tables() -> ([u8; 288], [u16; 288], [u8; 32], [u16; 32]) {
    let mut ll_len = [0u8; 288];
    for b in &mut ll_len[0..=143] {
        *b = 8;
    }
    for b in &mut ll_len[144..=255] {
        *b = 9;
    }
    for b in &mut ll_len[256..=279] {
        *b = 7;
    }
    for b in &mut ll_len[280..=287] {
        *b = 8;
    }
    let ll_c = canonical_codes(&ll_len);
    let mut ll_code = [0u16; 288];
    ll_code.copy_from_slice(&ll_c);

    let dist_len = [5u8; 32];
    let mut dist_code = [0u16; 32];
    for (i, c) in dist_code.iter_mut().enumerate() {
        *c = i as u16;
    }
    (ll_len, ll_code, dist_len, dist_code)
}

/// RLE-encodes combined litlen+dist code lengths using RFC 1951 symbols 0..18.
fn rle_code_lengths(lens: &[u8]) -> Vec<(u8, u8, u8)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < lens.len() {
        let val = lens[i];
        let mut run = 1usize;
        while i + run < lens.len() && lens[i + run] == val {
            run += 1;
        }
        if val == 0 {
            let mut rem = run;
            while rem >= 11 {
                let take = rem.min(138);
                out.push((18, (take - 11) as u8, 7));
                rem -= take;
            }
            while rem >= 3 {
                let take = rem.min(10);
                out.push((17, (take - 3) as u8, 3));
                rem -= take;
            }
            for _ in 0..rem {
                out.push((0, 0, 0));
            }
        } else {
            out.push((val, 0, 0));
            let mut rem = run - 1;
            while rem >= 3 {
                let take = rem.min(6);
                out.push((16, (take - 3) as u8, 2));
                rem -= take;
            }
            for _ in 0..rem {
                out.push((val, 0, 0));
            }
        }
        i += run;
    }
    out
}

/// Safe 8-byte SWAR match-length scan for LZ77 (`u64::from_le_bytes` XOR + trailing zeros).
#[optimize(speed)]
#[inline]
fn lz77_match_len(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let (ac, ar) = a[..n].as_chunks::<8>();
    let (bc, br) = b[..n].as_chunks::<8>();
    let mut matched = 0usize;
    for (ca, cb) in ac.iter().zip(bc.iter()) {
        let diff = u64::from_le_bytes(*ca) ^ u64::from_le_bytes(*cb);
        if diff != 0 {
            return matched + (diff.trailing_zeros() / 8) as usize;
        }
        matched += 8;
    }
    for (&ba, &bb) in ar.iter().zip(br.iter()) {
        if ba != bb {
            break;
        }
        matched += 1;
    }
    matched
}

#[optimize(speed)]
fn lz77_tokenize(input: &[u8]) -> Result<Vec<Token>, DeflateError> {
    const HASH_BITS: usize = 15;
    const HASH_SIZE: usize = 1 << HASH_BITS;
    const WIN_SIZE: usize = 32768;
    const WIN_MASK: usize = WIN_SIZE - 1;
    const MAX_CHAIN: usize = 64;

    if input.len() < 3 {
        return Ok(input.iter().copied().map(Token::Lit).collect());
    }
    if input.len() <= 64 {
        // Small-buffer fast path: direct match scan without 256 KiB hash tables.
        let mut tokens = Vec::with_capacity(input.len());
        let mut pos = 0usize;
        while pos < input.len() {
            let max_len = (input.len() - pos).min(258);
            let mut best_len = 2usize;
            let mut best_dist = 0usize;
            if max_len >= 3 {
                for c in (0..pos).rev() {
                    if input[c] == input[pos] && input[c + best_len] == input[pos + best_len] {
                        let l = lz77_match_len(&input[c..c + max_len], &input[pos..pos + max_len]);
                        if l > best_len {
                            best_len = l;
                            best_dist = pos - c;
                            if best_len == max_len {
                                break;
                            }
                        }
                    }
                }
            }
            if best_len >= 3 {
                tokens.push(Token::Match {
                    len: best_len as u16,
                    dist: best_dist as u16,
                });
                pos += best_len;
            } else {
                tokens.push(Token::Lit(input[pos]));
                pos += 1;
            }
        }
        return Ok(tokens);
    }

    let (mut head, _g_head) = try_alloc_vec::<i32>(HASH_SIZE).map_err(|()| DeflateError::NoMem)?;
    head.resize(HASH_SIZE, -1);
    let (mut prev, _g_prev) = try_alloc_vec::<i32>(WIN_SIZE).map_err(|()| DeflateError::NoMem)?;
    prev.resize(WIN_SIZE, -1);
    let (mut tokens, _g_tok) = try_alloc_vec::<Token>(input.len().min(65536))
        .map_err(|()| DeflateError::NoMem)?;

    let hash3 = |pos: usize| -> usize {
        let h = (usize::from(input[pos]) << 10)
            ^ (usize::from(input[pos + 1]) << 5)
            ^ usize::from(input[pos + 2]);
        h & (HASH_SIZE - 1)
    };

    let find_best = |pos: usize, head: &[i32], prev: &[i32]| -> (usize, usize) {
        if pos + 3 > input.len() {
            return (0, 0);
        }
        let max_len = (input.len() - pos).min(258);
        let h = hash3(pos);
        let mut cur = head[h];
        let mut best_len = 2usize;
        let mut best_dist = 0usize;
        let mut steps = 0usize;
        while cur >= 0 && steps < MAX_CHAIN {
            let c = cur as usize;
            let dist = pos - c;
            if dist > WIN_SIZE {
                break;
            }
            if input[c + best_len] == input[pos + best_len] && input[c] == input[pos] {
                let l = lz77_match_len(&input[c..c + max_len], &input[pos..pos + max_len]);
                if l > best_len {
                    best_len = l;
                    best_dist = dist;
                    if best_len == max_len {
                        break;
                    }
                }
            }
            let next = prev[c & WIN_MASK];
            if next >= cur {
                break;
            }
            cur = next;
            steps += 1;
        }
        if best_len >= 3 {
            (best_len, best_dist)
        } else {
            (0, 0)
        }
    };

    let insert = |pos: usize, head: &mut [i32], prev: &mut [i32]| {
        if pos + 3 <= input.len() {
            let h = hash3(pos);
            prev[pos & WIN_MASK] = head[h];
            head[h] = pos as i32;
        }
    };

    let mut pos = 0usize;
    while pos < input.len() {
        let (best_len, best_dist) = find_best(pos, &head, &prev);
        insert(pos, &mut head, &mut prev);

        if best_len >= 3 {
            // One-step lazy match check for better compression ratio.
            if best_len < 64 && pos + 1 < input.len() {
                let (next_len, _) = find_best(pos + 1, &head, &prev);
                if next_len > best_len + 1 {
                    tokens.push(Token::Lit(input[pos]));
                    pos += 1;
                    continue;
                }
            }
            tokens.push(Token::Match {
                len: best_len as u16,
                dist: best_dist as u16,
            });
            for k in 1..best_len {
                insert(pos + k, &mut head, &mut prev);
            }
            pos += best_len;
        } else {
            tokens.push(Token::Lit(input[pos]));
            pos += 1;
        }
    }

    Ok(tokens)
}

fn emit_stored(bw: &mut BitWriter, input: &[u8]) {
    if input.is_empty() {
        bw.write_bits(1, 1); // BFINAL = 1
        bw.write_bits(0, 2); // BTYPE = 00
        bw.align_byte();
        bw.write_bits(0, 16);
        bw.write_bits(0xFFFF, 16);
        return;
    }
    let mut off = 0usize;
    while off < input.len() {
        let chunk = (input.len() - off).min(65535);
        let bfinal = u32::from(off + chunk == input.len());
        bw.write_bits(bfinal, 1);
        bw.write_bits(0, 2);
        bw.align_byte();
        let len = chunk as u16;
        let nlen = !len;
        bw.write_bits(u32::from(len), 16);
        bw.write_bits(u32::from(nlen), 16);
        bw.out.extend_from_slice(&input[off..off + chunk]);
        off += chunk;
    }
}

/// Compresses `input` into a raw RFC 1951 DEFLATE stream (`deflateInit2(..., -15, ...)`).
///
/// Picks the smallest valid RFC 1951 encoding among Stored (`BTYPE=00`), Fixed Huffman
/// (`BTYPE=01`), and Dynamic Huffman (`BTYPE=10`) with LZ77 matching.
pub(crate) fn raw_deflate(input: &[u8]) -> Result<Vec<u8>, DeflateError> {
    let bound = input.len() + (input.len() / 16384) * 5 + 32;
    let (out_buf, _out_guard) = try_alloc_vec::<u8>(bound).map_err(|()| DeflateError::NoMem)?;

    if input.is_empty() {
        // Minimal valid empty DEFLATE stream: BFINAL=1, BTYPE=01, EOB(256)=0000000 -> [0x03, 0x00].
        let mut bw = BitWriter::with_vec(out_buf);
        bw.write_bits(1, 1);
        bw.write_bits(1, 2);
        bw.write_huff(0, 7);
        return Ok(bw.finish());
    }

    let tokens = lz77_tokenize(input)?;

    let mut ll_freqs = [0u32; 286];
    let mut dist_freqs = [0u32; 30];
    ll_freqs[256] = 1; // EOB
    let mut extra_bits_total = 0u64;
    for &tok in &tokens {
        match tok {
            Token::Lit(b) => ll_freqs[usize::from(b)] += 1,
            Token::Match { len, dist } => {
                let (lc, _, le) = len_code_and_extra(len);
                let (dc, _, de) = dist_code_and_extra(dist);
                ll_freqs[lc] += 1;
                dist_freqs[dc] += 1;
                extra_bits_total += u64::from(le + de);
            }
        }
    }

    // Stored cost in bits (worst-case alignment).
    let stored_chunks = input.len().div_ceil(65535);
    let stored_bits = (input.len() as u64 + (stored_chunks as u64) * 5) * 8;

    // Fixed Huffman cost in bits.
    let (fix_ll_len, fix_ll_code, fix_d_len, fix_d_code) = fixed_encode_tables();
    let mut fixed_bits = 3u64 + extra_bits_total;
    for i in 0..286 {
        fixed_bits += u64::from(ll_freqs[i]) * u64::from(fix_ll_len[i]);
    }
    for i in 0..30 {
        fixed_bits += u64::from(dist_freqs[i]) * u64::from(fix_d_len[i]);
    }

    // Dynamic Huffman cost in bits.
    let dyn_ll_len = build_huffman_lengths(&ll_freqs, 15);
    let mut dyn_d_len = build_huffman_lengths(&dist_freqs, 15);
    if dyn_d_len.iter().all(|&l| l == 0) {
        dyn_d_len[0] = 1; // RFC 1951: HDIST >= 1 with at least one entry
    }
    let mut hlit = 286usize;
    while hlit > 257 && dyn_ll_len[hlit - 1] == 0 {
        hlit -= 1;
    }
    let mut hdist = 30usize;
    while hdist > 1 && dyn_d_len[hdist - 1] == 0 {
        hdist -= 1;
    }
    let mut combined = Vec::with_capacity(hlit + hdist);
    combined.extend_from_slice(&dyn_ll_len[..hlit]);
    combined.extend_from_slice(&dyn_d_len[..hdist]);
    let rle = rle_code_lengths(&combined);
    let mut cl_freqs = [0u32; 19];
    let mut rle_extra_bits = 0u64;
    for &(sym, _, eb) in &rle {
        cl_freqs[usize::from(sym)] += 1;
        rle_extra_bits += u64::from(eb);
    }
    let cl_len = build_huffman_lengths(&cl_freqs, 7);
    let mut hclen = 19usize;
    while hclen > 4 && cl_len[CL_ORDER[hclen - 1]] == 0 {
        hclen -= 1;
    }
    let mut dyn_bits = 3u64 + 5 + 5 + 4 + (hclen as u64) * 3 + rle_extra_bits + extra_bits_total;
    for i in 0..19 {
        dyn_bits += u64::from(cl_freqs[i]) * u64::from(cl_len[i]);
    }
    for i in 0..286 {
        dyn_bits += u64::from(ll_freqs[i]) * u64::from(dyn_ll_len[i]);
    }
    for i in 0..30 {
        dyn_bits += u64::from(dist_freqs[i]) * u64::from(dyn_d_len[i]);
    }

    let mut bw = BitWriter::with_vec(out_buf);
    if stored_bits <= fixed_bits && stored_bits <= dyn_bits {
        emit_stored(&mut bw, input);
    } else if fixed_bits <= dyn_bits {
        bw.write_bits(1, 1); // BFINAL = 1
        bw.write_bits(1, 2); // BTYPE = 01
        for &tok in &tokens {
            match tok {
                Token::Lit(b) => {
                    let s = usize::from(b);
                    bw.write_huff(fix_ll_code[s], fix_ll_len[s]);
                }
                Token::Match { len, dist } => {
                    let (lc, lv, le) = len_code_and_extra(len);
                    bw.write_huff(fix_ll_code[lc], fix_ll_len[lc]);
                    bw.write_bits(lv, le);
                    let (dc, dv, de) = dist_code_and_extra(dist);
                    bw.write_huff(fix_d_code[dc], fix_d_len[dc]);
                    bw.write_bits(dv, de);
                }
            }
        }
        bw.write_huff(fix_ll_code[256], fix_ll_len[256]);
    } else {
        let dyn_ll_code = canonical_codes(&dyn_ll_len);
        let dyn_d_code = canonical_codes(&dyn_d_len);
        let cl_code = canonical_codes(&cl_len);

        bw.write_bits(1, 1); // BFINAL = 1
        bw.write_bits(2, 2); // BTYPE = 10
        bw.write_bits((hlit - 257) as u32, 5);
        bw.write_bits((hdist - 1) as u32, 5);
        bw.write_bits((hclen - 4) as u32, 4);
        for &ord in &CL_ORDER[..hclen] {
            bw.write_bits(u32::from(cl_len[ord]), 3);
        }
        for &(sym, ev, eb) in &rle {
            let s = usize::from(sym);
            bw.write_huff(cl_code[s], cl_len[s]);
            bw.write_bits(u32::from(ev), u32::from(eb));
        }
        for &tok in &tokens {
            match tok {
                Token::Lit(b) => {
                    let s = usize::from(b);
                    bw.write_huff(dyn_ll_code[s], dyn_ll_len[s]);
                }
                Token::Match { len, dist } => {
                    let (lc, lv, le) = len_code_and_extra(len);
                    bw.write_huff(dyn_ll_code[lc], dyn_ll_len[lc]);
                    bw.write_bits(lv, le);
                    let (dc, dv, de) = dist_code_and_extra(dist);
                    bw.write_huff(dyn_d_code[dc], dyn_d_len[dc]);
                    bw.write_bits(dv, de);
                }
            }
        }
        bw.write_huff(dyn_ll_code[256], dyn_ll_len[256]);
    }

    Ok(bw.finish())
}

// ============================================================================
// RFC 1950 Zlib Wrapper (Adler-32 + header/trailer)
// ============================================================================

/// Computes the RFC 1950 Adler-32 checksum (`MOD_ADLER = 65521`).
///
/// Uses 4096-byte outer chunks (`<= 256` 16-byte SIMD blocks) with 16-lane `s`/`p`
/// accumulators so `b` stays below `2.44e9 < u32::MAX` without intermediate modulo.
#[optimize(speed)]
pub(crate) fn adler32(data: &[u8]) -> u32 {
    const MOD_ADLER: u32 = 65_521;
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for chunk in data.chunks(4096) {
        let (blocks, rem) = chunk.as_chunks::<16>();
        if !blocks.is_empty() {
            let mut s = [0u32; 16];
            let mut p = [0u32; 16];
            for blk in blocks {
                for i in 0..16 {
                    s[i] += u32::from(blk[i]);
                    p[i] += s[i];
                }
            }
            let mut sum_s = 0u32;
            let mut sum_p = 0u32;
            let mut sum_is = 0u32;
            for i in 0..16 {
                sum_s += s[i];
                sum_p += p[i];
                sum_is += (i as u32) * s[i];
            }
            b += (16 * blocks.len() as u32) * a + 16 * sum_p - sum_is;
            a += sum_s;
        }
        for &byte in rem {
            a += u32::from(byte);
            b += a;
        }
        a %= MOD_ADLER;
        b %= MOD_ADLER;
    }
    (b << 16) | a
}

/// Compresses `input` into a standard RFC 1950 zlib stream (`zlib` `compress()`):
/// 2-byte header (`0x78 0x9C`: CM=8, CINFO=7, FDICT=0, FLEVEL=2) + raw RFC 1951 DEFLATE +
/// 4-byte big-endian Adler-32 trailer.
pub(crate) fn zlib_compress(input: &[u8]) -> Result<Vec<u8>, DeflateError> {
    let raw = raw_deflate(input)?;
    let total = raw.len().checked_add(6).ok_or(DeflateError::NoMem)?;
    let (mut out, _guard) = try_alloc_vec::<u8>(total).map_err(|()| DeflateError::NoMem)?;
    out.push(0x78); // CM=8 (DEFLATE), CINFO=7 (32K window)
    out.push(0x9C); // FLEVEL=2 (default), FDICT=0, FCHECK=28 ((0x789C % 31) == 0)
    out.extend_from_slice(&raw);
    out.extend_from_slice(&adler32(input).to_be_bytes());
    Ok(out)
}

/// Decompresses an RFC 1950 zlib stream (`zlib` `uncompress()`) into at most `max_out` bytes,
/// validating the 2-byte CMF/FLG header (`CM==8`, `CINFO<=7`, `FDICT==0`, FCHECK mod 31) and
/// the trailing 4-byte big-endian Adler-32 checksum.
pub(crate) fn zlib_uncompress(input: &[u8], max_out: usize) -> Result<Vec<u8>, InflateError> {
    if input.len() < 6 {
        return Err(InflateError::Zlib(Z_DATA_ERROR));
    }
    let cmf = input[0];
    let flg = input[1];
    if (cmf & 0x0f) != 8
        || (cmf >> 4) > 7
        || (flg & 0x20) != 0
        || !((u16::from(cmf) << 8) | u16::from(flg)).is_multiple_of(31)
    {
        return Err(InflateError::Zlib(Z_DATA_ERROR));
    }
    let (out, consumed) = raw_inflate_with_pos(&input[2..], max_out)?;
    let trailer_start = 2usize.checked_add(consumed).ok_or(InflateError::Zlib(Z_DATA_ERROR))?;
    let trailer_end = trailer_start.checked_add(4).ok_or(InflateError::Zlib(Z_DATA_ERROR))?;
    if trailer_end > input.len() {
        return Err(InflateError::Zlib(Z_DATA_ERROR));
    }
    let expected_adler = u32::from_be_bytes([
        input[trailer_start],
        input[trailer_start + 1],
        input[trailer_start + 2],
        input[trailer_start + 3],
    ]);
    if adler32(&out) != expected_adler {
        return Err(InflateError::Zlib(Z_DATA_ERROR));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_known_vectors() {
        assert_eq!(crc32(0, b""), 0x0000_0000);
        assert_eq!(crc32(0, b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(0, b"contents of a.txt"), 0xE0B6_F309);
        assert_eq!(crc32(0, b"aaaaaaaaaaaaaaaaaaaaaaa"), 0x6E4C_F508);
    }

    #[test]
    fn inflate_zlib_vector_from_zipfile2() {
        // Raw DEFLATE bytes from zipfile2.test archive2 (`a` * 23).
        let raw = [0x4B, 0x4C, 0xC4, 0x0A, 0x00];
        let out = raw_inflate(&raw, 23).unwrap();
        assert_eq!(out, vec![b'a'; 23]);
        // Truncated expected_out -> Z_OK (0), matching zipfile2-4.1.
        assert_eq!(raw_inflate(&raw, 22), Err(InflateError::Zlib(Z_OK)));
    }

    #[test]
    fn deflate_inflate_roundtrips() {
        let cases: Vec<Vec<u8>> = vec![
            vec![],
            b"x".to_vec(),
            b"abcde".to_vec(),
            b"aaaaaaaaaabbbbbbbbbb".to_vec(),
            b"The quick brown fox jumps over the lazy dog. ".repeat(400),
            (0..200_000u32)
                .map(|i| ((i.wrapping_mul(2_654_435_761)) >> 24) as u8)
                .collect(),
            // Highly skewed byte distribution to exercise deep/length-limited Huffman trees.
            {
                let mut v = Vec::new();
                for b in 0..=255u8 {
                    let rep = if b < 8 { 1 << b } else { 1 };
                    v.extend(std::iter::repeat_n(b, rep));
                }
                v
            },
        ];
        for (idx, data) in cases.iter().enumerate() {
            let cmp = raw_deflate(data).expect("deflate ok");
            let dec = raw_inflate(&cmp, data.len()).expect("inflate ok");
            assert_eq!(&dec, data, "roundtrip failed on case {idx}");
        }
        // Check repetitive input actually compresses smaller than original.
        let rep = b"aaaaaaaaaabbbbbbbbbb";
        let cmp = raw_deflate(rep).unwrap();
        assert!(cmp.len() < rep.len(), "expected compression: {} < {}", cmp.len(), rep.len());
    }

    #[test]
    fn adler32_known_vectors() {
        fn adler32_scalar_ref(data: &[u8]) -> u32 {
            const MOD_ADLER: u32 = 65_521;
            let mut a = 1u32;
            let mut b = 0u32;
            for &byte in data {
                a = (a + u32::from(byte)) % MOD_ADLER;
                b = (b + a) % MOD_ADLER;
            }
            (b << 16) | a
        }

        assert_eq!(adler32(b""), 0x0000_0001);
        assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
        assert_eq!(adler32(b"123456789"), 0x091E_01DE);

        // Compare 16-lane SIMD Adler-32 against scalar reference across boundary lengths.
        let mut sizes: Vec<usize> = vec![0];
        sizes.extend(1..=33);
        sizes.extend([4095, 4096, 4097, 4098, 5552, 12_000, 65_536, 200_000]);
        for &len in &sizes {
            let buf: Vec<u8> = (0..len)
                .map(|i| ((i.wrapping_mul(131) ^ (i >> 3)) & 0xFF) as u8)
                .collect();
            assert_eq!(adler32(&buf), adler32_scalar_ref(&buf), "len={len}");
        }
        // Worst-case all-0xFF overflow stress test.
        let all_ff = vec![0xFFu8; 100_000];
        assert_eq!(adler32(&all_ff), adler32_scalar_ref(&all_ff));
    }

    #[test]
    fn zlib_compress_uncompress_roundtrips_and_validation() {
        // Known C zlib compress() output for b"hello world"
        let c_zlib_hello = [
            0x78, 0x9C, 0xCB, 0x48, 0xCD, 0xC9, 0xC9, 0x57, 0x28, 0xCF, 0x2F, 0xCA, 0x49, 0x01,
            0x00, 0x1A, 0x0B, 0x04, 0x5D,
        ];
        assert_eq!(zlib_uncompress(&c_zlib_hello, 11).unwrap(), b"hello world");
        // Larger max_out is permitted by zlib uncompress() (returns actual uncompressed length).
        assert_eq!(zlib_uncompress(&c_zlib_hello, 64).unwrap(), b"hello world");
        // Undersized max_out fails.
        assert!(zlib_uncompress(&c_zlib_hello, 5).is_err());

        // Corrupted Adler-32 checksum must fail.
        let mut bad_adler = c_zlib_hello;
        bad_adler[18] ^= 0x01;
        assert_eq!(zlib_uncompress(&bad_adler, 11), Err(InflateError::Zlib(Z_DATA_ERROR)));

        // Bad CMF/FLG check bits, non-deflate CM, CINFO>7, FDICT=1, truncated input must fail.
        let mut bad_hdr = c_zlib_hello;
        bad_hdr[1] ^= 0x01;
        assert_eq!(zlib_uncompress(&bad_hdr, 11), Err(InflateError::Zlib(Z_DATA_ERROR)));
        assert_eq!(zlib_uncompress(&[0x78, 0xBB, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01], 10), Err(InflateError::Zlib(Z_DATA_ERROR)));
        assert_eq!(zlib_uncompress(&[0x88, 0x1E, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01], 10), Err(InflateError::Zlib(Z_DATA_ERROR)));
        assert_eq!(zlib_uncompress(&c_zlib_hello[..5], 11), Err(InflateError::Zlib(Z_DATA_ERROR)));

        for data in [
            b"".as_slice(),
            b"abc".as_slice(),
            b"aaaaaaaaaaaaaaaaaaaaaaaaaaaa".as_slice(),
            &b"SQLite archive test payload 0123456789\n".repeat(200),
        ] {
            let z = zlib_compress(data).expect("zlib_compress ok");
            assert_eq!(z[0], 0x78);
            assert_eq!(z[1], 0x9C);
            let out = zlib_uncompress(&z, data.len()).expect("zlib_uncompress ok");
            assert_eq!(out.as_slice(), data);
        }
    }
}
