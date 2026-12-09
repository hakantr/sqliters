//! Fixed-range 1-based page bitmap ported conceptually from `sqlite/src/bitvec.c`.
//!
//! Used by the pager and rollback journal to track which pages (1..=`max_page`)
//! have already had their original pre-images journaled in the current transaction,
//! and by `PRAGMA integrity_check` to detect duplicate page references.

use crate::error::{ErrorCode, Result, SqliteError};
use crate::limits::Pgno;

/// Compact 1-based bitmap over page numbers `1..=size`.
#[derive(Debug, Clone)]
pub struct Bitvec {
    size: u32,
    count_set: u32,
    words: Vec<u64>,
}

impl Bitvec {
    /// Creates an empty `Bitvec` tracking pages `1..=size`.
    pub fn new(size: u32) -> Self {
        let word_count = (size as usize).div_ceil(64);
        Self {
            size,
            count_set: 0,
            words: vec![0u64; word_count],
        }
    }

    /// Maximum 1-based index (`Pgno`) representable without resizing.
    #[inline]
    pub const fn size(&self) -> u32 {
        self.size
    }

    /// Number of bits currently set.
    #[inline]
    pub const fn len(&self) -> u32 {
        self.count_set
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.count_set == 0
    }

    /// Grows the upper bound if `new_size > self.size`.
    pub fn grow_to(&mut self, new_size: u32) {
        if new_size > self.size {
            let word_count = (new_size as usize).div_ceil(64);
            if word_count > self.words.len() {
                self.words.resize(word_count, 0);
            }
            self.size = new_size;
        }
    }

    /// Tests whether 1-based page `pgno` is set (`sqlite3BitvecTest`).
    #[inline]
    pub fn test(&self, pgno: Pgno) -> bool {
        if pgno == 0 || pgno > self.size {
            return false;
        }
        let idx = (pgno - 1) as usize;
        let word = idx / 64;
        let bit = idx % 64;
        (self.words[word] & (1u64 << bit)) != 0
    }

    /// Sets 1-based page `pgno` (`sqlite3BitvecSet`). Returns `true` if newly set, `false` if already set.
    pub fn set(&mut self, pgno: Pgno) -> Result<bool> {
        if pgno == 0 || pgno > self.size {
            return Err(SqliteError::new(
                ErrorCode::Range,
                format!("bitvec index {pgno} out of range 1..={}", self.size),
            ));
        }
        let idx = (pgno - 1) as usize;
        let word = idx / 64;
        let mask = 1u64 << (idx % 64);
        let was_set = (self.words[word] & mask) != 0;
        if !was_set {
            self.words[word] |= mask;
            self.count_set += 1;
        }
        Ok(!was_set)
    }

    /// Clears 1-based page `pgno` (`sqlite3BitvecClear`).
    pub fn clear(&mut self, pgno: Pgno) {
        if pgno == 0 || pgno > self.size {
            return;
        }
        let idx = (pgno - 1) as usize;
        let word = idx / 64;
        let mask = 1u64 << (idx % 64);
        if (self.words[word] & mask) != 0 {
            self.words[word] &= !mask;
            self.count_set -= 1;
        }
    }

    /// Resets all bits to 0.
    pub fn clear_all(&mut self) {
        self.words.fill(0);
        self.count_set = 0;
    }
}

// ---------------------------------------------------------------------------------------
// bitvec.c, line by line
// ---------------------------------------------------------------------------------------

use crate::membudget::{self, Kind, MemGuard, NoMem};

/// bitvec.c: `BITVEC_SZ`, the size of the Bitvec structure in bytes (what `sqlite3BitvecCreate`
/// asks the allocator for).
pub const BITVEC_SZ: usize = 512;
/// bitvec.c: `BITVEC_USIZE`, the union size rounded down to a pointer boundary (8-byte pointers).
const BITVEC_USIZE: usize = ((BITVEC_SZ - 3 * 4) / 8) * 8;
/// bitvec.c: `BITVEC_NELEM` (`BITVEC_TELEM` is `u8`).
const BITVEC_NELEM: usize = BITVEC_USIZE;
/// bitvec.c: `BITVEC_SZELEM`.
const BITVEC_SZELEM: u32 = 8;
/// bitvec.c: `BITVEC_NBIT`, the number of bits in the bitmap array.
const BITVEC_NBIT: u32 = (BITVEC_NELEM as u32) * BITVEC_SZELEM;
/// bitvec.c: `BITVEC_NINT`, the number of `u32` values in the hash table.
const BITVEC_NINT: usize = BITVEC_USIZE / 4;
/// bitvec.c: `BITVEC_MXHASH`, the most entries before sub-dividing and re-hashing.
const BITVEC_MXHASH: u32 = (BITVEC_NINT / 2) as u32;
/// bitvec.c: `BITVEC_NPTR`.
const BITVEC_NPTR: u32 = (BITVEC_USIZE / 8) as u32;

/// bitvec.c: `BITVEC_HASH(X)` (`(X)*1 % BITVEC_NINT`).
#[inline]
fn bitvec_hash(x: u32) -> usize {
    (x as usize) % BITVEC_NINT
}

/// The union `Bitvec.u`: which member is live follows from `iSize` and `iDivisor` exactly as
/// in bitvec.c ("If iSize<=BITVEC_NBIT ... straight bitmap; iDivisor==0 ... hash; otherwise
/// sub-bitmaps").
#[derive(Debug)]
enum Repr {
    Bitmap(Box<[u8; BITVEC_NELEM]>),
    Hash(Box<[u32; BITVEC_NINT]>),
    Sub(Vec<Option<Box<SqliteBitvec>>>),
}

/// `struct Bitvec` of bitvec.c.
#[derive(Debug)]
pub struct SqliteBitvec {
    /// Maximum bit index.
    i_size: u32,
    /// Number of bits that are set (aHash only).
    n_set: u32,
    /// Number of bits handled by each apSub[] entry.
    i_divisor: u32,
    u: Repr,
    /// The 512 bytes `sqlite3MallocZero(sizeof(*p))` took.
    _guard: MemGuard,
}

impl SqliteBitvec {
    /// `sqlite3BitvecCreate(iSize)`: `sqlite3MallocZero(sizeof(*p))`, `Err` when it fails.
    pub fn create(i_size: u32) -> core::result::Result<Box<Self>, NoMem> {
        let guard = membudget::charge(BITVEC_SZ, Kind::Heap)?;
        let u = if i_size <= BITVEC_NBIT {
            Repr::Bitmap(Box::new([0u8; BITVEC_NELEM]))
        } else {
            Repr::Hash(Box::new([0u32; BITVEC_NINT]))
        };
        Ok(Box::new(Self { i_size, n_set: 0, i_divisor: 0, u, _guard: guard }))
    }

    /// `sqlite3BitvecTestNotNull(p, i)`.
    pub fn test_not_null(&self, i: u32) -> bool {
        let mut i = i.wrapping_sub(1);
        if i >= self.i_size {
            return false;
        }
        let mut p = self;
        while p.i_divisor != 0 {
            let bin = (i / p.i_divisor) as usize;
            i %= p.i_divisor;
            let Repr::Sub(sub) = &p.u else { unreachable!() };
            match &sub[bin] {
                Some(s) => p = s,
                None => return false,
            }
        }
        if p.i_size <= BITVEC_NBIT {
            let Repr::Bitmap(map) = &p.u else { unreachable!() };
            (map[(i / BITVEC_SZELEM) as usize] & (1 << (i & (BITVEC_SZELEM - 1)))) != 0
        } else {
            let Repr::Hash(hash) = &p.u else { unreachable!() };
            let mut h = bitvec_hash(i);
            i += 1;
            while hash[h] != 0 {
                if hash[h] == i {
                    return true;
                }
                h = (h + 1) % BITVEC_NINT;
            }
            false
        }
    }

    /// `sqlite3BitvecSize(p)`.
    pub fn size_of(&self) -> u32 {
        self.i_size
    }

    /// `sqlite3BitvecSet(p, i)`: sub-bitmaps are allocated here, which is the only way it fails.
    pub fn set_bit(&mut self, i: u32) -> core::result::Result<(), NoMem> {
        debug_assert!(i > 0 && i <= self.i_size);
        let mut i = i - 1;
        let mut p: &mut SqliteBitvec = self;
        while p.i_size > BITVEC_NBIT && p.i_divisor != 0 {
            let bin = (i / p.i_divisor) as usize;
            i %= p.i_divisor;
            let div = p.i_divisor;
            let Repr::Sub(sub) = &mut p.u else { unreachable!() };
            if sub[bin].is_none() {
                sub[bin] = Some(Self::create(div)?);
            }
            let Some(next) = sub[bin].as_deref_mut() else { unreachable!() };
            p = next;
        }
        if p.i_size <= BITVEC_NBIT {
            let Repr::Bitmap(map) = &mut p.u else { unreachable!() };
            map[(i / BITVEC_SZELEM) as usize] |= 1 << (i & (BITVEC_SZELEM - 1));
            return Ok(());
        }
        let mut h = bitvec_hash(i);
        i += 1;
        // "if there wasn't a hash collision, and this doesn't completely fill the hash, then
        // just add it without worrying about sub-dividing and re-hashing."
        let rehash;
        {
            let Repr::Hash(hash) = &p.u else { unreachable!() };
            if hash[h] == 0 {
                rehash = p.n_set >= (BITVEC_NINT as u32 - 1);
            } else {
                // there was a collision, check to see if it's already in the hash
                loop {
                    if hash[h] == i {
                        return Ok(());
                    }
                    h += 1;
                    if h >= BITVEC_NINT {
                        h = 0;
                    }
                    if hash[h] == 0 {
                        break;
                    }
                }
                rehash = true;
            }
        }
        // bitvec_set_rehash: "check to see if this is going to make our hash too full"
        if rehash && p.n_set >= BITVEC_MXHASH {
            // sqlite3StackAllocRaw(0, sizeof(p->u.aHash)): sqlite3Malloc() of 496 bytes
            let _tmp = membudget::charge(BITVEC_USIZE, Kind::Heap)?;
            let Repr::Hash(hash) = &p.u else { unreachable!() };
            let ai_values: [u32; BITVEC_NINT] = **hash;
            p.u = Repr::Sub((0..BITVEC_NPTR).map(|_| None).collect());
            p.i_divisor = p.i_size / BITVEC_NPTR;
            if p.i_size % BITVEC_NPTR != 0 {
                p.i_divisor += 1;
            }
            if p.i_divisor < BITVEC_NBIT {
                p.i_divisor = BITVEC_NBIT;
            }
            let mut rc = p.set_bit(i);
            for v in ai_values {
                if v != 0 && p.set_bit(v).is_err() {
                    rc = Err(NoMem);
                }
            }
            return rc;
        }
        // bitvec_set_end
        p.n_set += 1;
        let Repr::Hash(hash) = &mut p.u else { unreachable!() };
        hash[h] = i;
        Ok(())
    }

    /// `sqlite3BitvecClear(p, i, pBuf)`: the temporary space is a local array here.
    pub fn clear_bit(&mut self, i: u32) {
        debug_assert!(i > 0);
        let mut i = i - 1;
        let mut p: &mut SqliteBitvec = self;
        while p.i_divisor != 0 {
            let bin = (i / p.i_divisor) as usize;
            i %= p.i_divisor;
            let Repr::Sub(sub) = &mut p.u else { unreachable!() };
            match sub[bin].as_deref_mut() {
                Some(s) => p = s,
                None => return,
            }
        }
        if p.i_size <= BITVEC_NBIT {
            let Repr::Bitmap(map) = &mut p.u else { unreachable!() };
            map[(i / BITVEC_SZELEM) as usize] &= !(1u8 << (i & (BITVEC_SZELEM - 1)));
        } else {
            let Repr::Hash(hash) = &mut p.u else { unreachable!() };
            let ai_values: [u32; BITVEC_NINT] = **hash;
            hash.fill(0);
            p.n_set = 0;
            for v in ai_values {
                if v != 0 && v != i + 1 {
                    let mut h = bitvec_hash(v - 1);
                    p.n_set += 1;
                    while hash[h] != 0 {
                        h += 1;
                        if h >= BITVEC_NINT {
                            h = 0;
                        }
                    }
                    hash[h] = v;
                }
            }
        }
    }
}

/// `sqlite3BitvecTest(p, i)` for an optional Bitvec (`p!=0 && TestNotNull`).
pub fn bitvec_test(p: Option<&SqliteBitvec>, i: u32) -> bool {
    p.is_some_and(|p| p.test_not_null(i))
}

/// `sqlite3BitvecBuiltinTest(sz, aOp)` (bitvec.c, `#ifndef SQLITE_UNTESTABLE`): runs the
/// program `aOp` (modified in place, as in C) against a Bitvec and a linear bit array and
/// returns 0 when they agree, -1 on an allocation failure, otherwise the first differing bit.
pub fn bitvec_builtin_test(sz: i32, a_op: &mut [i32]) -> i32 {
    let mut rc: i32 = -1;
    // Allocate the Bitvec to be tested and a linear array of bits to act as the reference
    let p_bitvec: core::result::Result<Box<SqliteBitvec>, NoMem>;
    let mut pv: Option<Vec<u8>> = None;
    let mut pv_guard: Option<MemGuard> = None;
    let mut pv_failed = false;
    if sz <= 0 {
        p_bitvec = SqliteBitvec::create(2u32.wrapping_mul((sz as u32).wrapping_neg()));
    } else {
        p_bitvec = SqliteBitvec::create(sz as u32);
        let len = ((7 + sz as i64) / 8 + 1) as usize;
        match membudget::alloc_zeroed(len, Kind::Heap) {
            Ok((v, g)) => {
                pv = Some(v);
                pv_guard = Some(g);
            }
            Err(NoMem) => pv_failed = true,
        }
    }
    // pTmpSpace = sqlite3_malloc64(BITVEC_SZ)
    let tmp = membudget::charge(BITVEC_SZ, Kind::Heap);
    let (Ok(mut p_bitvec), Ok(_tmp)) = (p_bitvec, tmp) else { return rc };
    if pv_failed {
        return rc;
    }
    let _keep = pv_guard;

    // NULL pBitvec tests
    let mut pc: usize = 0;
    let mut i: i32;
    loop {
        let op = a_op[pc];
        if op == 0 {
            break;
        }
        if op >= 6 {
            // SQLITE_DEBUG-only output opcodes are no-ops without it
            pc += 1;
            continue;
        }
        let mut nx;
        match op {
            1 | 2 | 5 => {
                nx = 4;
                i = a_op[pc + 2] - 1;
                a_op[pc + 2] += a_op[pc + 3];
            }
            _ => {
                nx = 2;
                let mut b = [0u8; 4];
                crate::prng::randomness(&mut b);
                i = i32::from_ne_bytes(b);
            }
        }
        a_op[pc + 1] -= 1;
        if a_op[pc + 1] > 0 {
            nx = 0;
        }
        pc += nx;
        i = ((i & 0x7fff_ffff) as i64 % sz as i64) as i32;
        let bit = (i + 1) as u32;
        if (op & 1) != 0 {
            if let Some(v) = pv.as_mut() {
                v[(bit >> 3) as usize] |= 1 << (bit & 7);
            }
            if op != 5 && p_bitvec.set_bit(bit).is_err() {
                return rc;
            }
        } else {
            if let Some(v) = pv.as_mut() {
                v[(bit >> 3) as usize] &= !(1u8 << (bit & 7));
            }
            p_bitvec.clear_bit(bit);
        }
    }

    // Test to make sure the linear array exactly matches the Bitvec object.
    if let Some(v) = pv.as_ref() {
        rc = i32::from(bitvec_test(None, 0))
            + i32::from(p_bitvec.test_not_null((sz as u32).wrapping_add(1)))
            + i32::from(p_bitvec.test_not_null(0))
            + (p_bitvec.size_of() as i32).wrapping_sub(sz);
        for b in 1..=sz {
            let linear = (v[(b >> 3) as usize] & (1 << (b & 7))) != 0;
            if linear != p_bitvec.test_not_null(b as u32) {
                rc = b;
                break;
            }
        }
    } else {
        rc = 0;
    }
    rc
}
