//! Core constants, R+ memory-budgeted buffers, vector math, random PRNG,
//! heap/sorting helpers, and model encode/decode for `ext/vec1` (`sqlite/ext/vec1/vec1.c`).
#![forbid(unsafe_code)]

use sqliters_types::{ErrorCode, Result, SqliteError, membudget};

// ============================================================================
// Constants (`sqlite/ext/vec1/vec1.c:26-73, 344-391, 1898-1966`)
// ============================================================================

pub const VEC1_DISTANCE_L2: u32 = 1;
pub const VEC1_DISTANCE_COS: u32 = 2;

pub const VEC1_TRAINING_DEFAULT_CODESIZE: i32 = 0;
pub const VEC1_TRAINING_DEFAULT_NBUCKET: i32 = 0;
pub const VEC1_TRAINING_DEFAULT_SVD_VERIFY: bool = false;
pub const VEC1_TRAINING_DEFAULT_NOPQ_ROUND: i32 = 5;
pub const VEC1_TRAINING_DEFAULT_RESIDUAL: bool = true;
pub const VEC1_TRAINING_DEFAULT_DISTANCE: u32 = VEC1_DISTANCE_L2;

pub const VEC1_MAX_K: i64 = 32 * 1024 * 1024;
pub const VEC1_VERSION: &str = "0.8";

pub const VEC1_HEADER_VERSION: u32 = 4;
pub const VEC1_HEADER_VERSION_BIN: u32 = 7;
pub const VEC1_CURRENT_FMTVERSION: i32 = 4;
pub const VEC1_HEADER_SIZE: usize = 6 * 4;

pub const VEC1_MODEL_INDEX: u32 = 0x01;
pub const VEC1_MODEL_ROTATE: u32 = 0x02;
pub const VEC1_MODEL_RESIDUAL: u32 = 0x04;
pub const VEC1_MODEL_BITQUANT: u32 = 0x08;
pub const VEC1_MODEL_WHT: u32 = 0x10;

pub const VEC1_TRANSPOSE_WIDTH: usize = 8;
pub const VEC1_MULTIMATCH_NVEC: usize = 4;
pub const VEC1_MULTIMATCH_NCENT: usize = 4;
pub const VEC1_COVAR_NVEC: usize = VEC1_MULTIMATCH_NVEC;

pub const VEC1_MAX_NTHREAD: i32 = 128;

pub const VEC1_BLOCKSIZE_MIN: i64 = 1024;
pub const VEC1_BLOCKSIZE_MAX: i64 = 16 * 1024 * 1024;
pub const VEC1_BLOCKSIZE_DEFAULT: i32 = 1024 * 1024;
pub const VEC1_BLOCKSIZE_MIN_DEFAULT: i32 = 16 * 1024;

pub const VEC1_VECSIZE_MIN: usize = 2;
pub const VEC1_VECSIZE_MAX: usize = 4096;

pub const VEC1_PQ_CODEBOOK_SZ: usize = 256;
pub const VEC1_PQ_BLOCKSIZE: usize = 16;

pub const VEC1_MIN_CODESIZE: i32 = 1;
pub const VEC1_MAX_CODESIZE: i32 = 256;
pub const VEC1_MIN_BUCKET: i32 = 0;
pub const VEC1_MAX_BUCKET: i32 = 65536;
pub const VEC1_MIN_NOPQ_ROUND: i32 = 1;
pub const VEC1_MAX_NOPQ_ROUND: i32 = 32;

pub const VEC1_PQ_KMEANS_NITER: usize = 30;
pub const VEC1_PQ_KMEANS_STOPVAL: f64 = 0.999;
pub const VEC1_PQ_TRAINING_SET_MIN: usize = VEC1_PQ_CODEBOOK_SZ * 2;
pub const VEC1_TRAINING_SZCHUNK: usize = 32 * 1024 * 1024;

pub const VEC1_QUANTIZE_NONE: i32 = 0;
pub const VEC1_QUANTIZE_PQ: i32 = 1;
pub const VEC1_QUANTIZE_OPQ: i32 = 2;
pub const VEC1_QUANTIZE_BQ: i32 = 3;

pub const VEC1_BUCKET_TOLERANCE: f64 = 0.00001;
pub const VEC1_INITIAL_STREAMING_ALLOC: usize = (128 * 1024) / 16;

pub const VEC1_QUERY_DEFAULT_NPROBE: f64 = 0.05;

// ============================================================================
// Error helpers
// ============================================================================

#[inline]
pub fn nomem() -> SqliteError {
    SqliteError::new(ErrorCode::NoMem, "out of memory")
}

#[inline]
pub fn corrupt_vtab() -> SqliteError {
    SqliteError::with_extended(
        sqliters_types::extended::SQLITE_CORRUPT_VTAB,
        "database disk image is malformed",
    )
}

/// Charge `n_bytes` against the R+ memory budget (`membudget::Kind::Heap`).
#[inline]
pub fn charge_bytes(n_bytes: usize) -> Result<membudget::MemGuard> {
    membudget::charge(n_bytes, membudget::Kind::Heap).map_err(|_| nomem())
}

/// Allocate a zero-initialized `Vec<T>` tracked under the R+ memory budget.
pub fn alloc_tracked_vec<T: Clone + Default>(len: usize) -> Result<(Vec<T>, membudget::MemGuard)> {
    let n_bytes = len
        .checked_mul(std::mem::size_of::<T>())
        .ok_or_else(nomem)?;
    let guard = charge_bytes(n_bytes.max(1))?;
    let mut v = Vec::new();
    v.try_reserve_exact(len).map_err(|_| nomem())?;
    v.resize(len, T::default());
    Ok((v, guard))
}

/// Dynamic byte buffer matching `Vec1Buffer` (`vec1.c:477, 701-745`), R+ tracked.
#[derive(Default)]
pub struct Vec1Buffer {
    pub a: Vec<u8>,
    pub n: usize,
    _guard: membudget::MemGuard,
}

impl Vec1Buffer {
    pub fn new() -> Self {
        Self {
            a: Vec::new(),
            n: 0,
            _guard: membudget::MemGuard::none(),
        }
    }

    pub fn clear(&mut self) {
        self.a = Vec::new();
        self.n = 0;
        self._guard = membudget::MemGuard::none();
    }

    /// `vec1BufferGrow` (`vec1.c:701`): ensure room for `n_byte` additional bytes beyond `self.n`.
    pub fn grow(&mut self, n_byte: usize) -> Result<()> {
        let cur_alloc = self.a.len();
        if n_byte > cur_alloc.saturating_sub(self.n) {
            let mut n_new = cur_alloc;
            if n_new == 0 {
                n_new = n_byte.checked_add(100).ok_or_else(nomem)?;
            }
            let target = self.n.checked_add(n_byte).ok_or_else(nomem)?;
            while n_new < target {
                n_new = n_new.checked_mul(2).ok_or_else(nomem)?;
            }
            let guard = charge_bytes(n_new)?;
            let mut new_vec = Vec::new();
            new_vec.try_reserve_exact(n_new).map_err(|_| nomem())?;
            new_vec.resize(n_new, 0);
            let copy_len = self.n.min(self.a.len());
            if copy_len > 0 {
                new_vec[..copy_len].copy_from_slice(&self.a[..copy_len]);
            }
            self.a = new_vec;
            self._guard = guard;
        }
        Ok(())
    }

    /// `vec1BufferSize` (`vec1.c:725`): ensure at least `n_byte` bytes allocated.
    pub fn ensure_size(&mut self, n_byte: usize) -> Result<()> {
        if n_byte > self.a.len() {
            let guard = charge_bytes(n_byte)?;
            let mut new_vec = Vec::new();
            new_vec.try_reserve_exact(n_byte).map_err(|_| nomem())?;
            new_vec.resize(n_byte, 0);
            let copy_len = self.n.min(self.a.len());
            if copy_len > 0 {
                new_vec[..copy_len].copy_from_slice(&self.a[..copy_len]);
            }
            self.a = new_vec;
            self._guard = guard;
        }
        Ok(())
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        &self.a[..self.n]
    }
}

// ============================================================================
// Big-endian integer & varint codecs (`vec1.c:398-448, 1076-1099, 7177-7218`)
// ============================================================================

#[inline]
pub fn put_u32(buf: &mut [u8], val: u32) {
    buf[0..4].copy_from_slice(&val.to_be_bytes());
}

#[inline]
pub fn get_u32(buf: &[u8]) -> u32 {
    u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]])
}

#[inline]
pub fn put_u64(buf: &mut [u8], val: u64) {
    buf[0..8].copy_from_slice(&val.to_be_bytes());
}

#[inline]
pub fn get_u64(buf: &[u8]) -> u64 {
    u64::from_be_bytes([
        buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7],
    ])
}

/// `vec1PutVarint` (`vec1.c:7177`).
pub fn put_varint(buf: &mut [u8], mut v: u64) -> usize {
    if v <= 0x7f {
        buf[0] = (v & 0x7f) as u8;
        return 1;
    }
    if v <= 0x3fff {
        buf[0] = (((v >> 7) & 0x7f) as u8) | 0x80;
        buf[1] = (v & 0x7f) as u8;
        return 2;
    }
    let mut a = [0u8; 10];
    let mut n_ret = 0usize;
    while v != 0 {
        a[n_ret] = (v & 0x7f) as u8;
        v >>= 7;
        n_ret += 1;
    }
    for ii in 0..n_ret {
        buf[ii] = a[n_ret - 1 - ii] | if ii == n_ret - 1 { 0x00 } else { 0x80 };
    }
    n_ret
}

/// `vec1GetVarint` (`vec1.c:7201`).
///
/// Mirrors C's `VEC1_META_PADDING` zero-padded buffer: reading past `buf.len()`
/// observes `0x00` bytes so truncated varints advance past the slice end and
/// trigger `SQLITE_CORRUPT_VTAB` in the caller without panicking.
pub fn get_varint(buf: &[u8]) -> (usize, u64) {
    let b0 = buf.first().copied().unwrap_or(0);
    let mut out = u64::from(b0 & 0x7f);
    let mut ii = 0usize;
    if (b0 & 0x80) != 0 {
        ii = 1;
        while ii < 9 {
            let b = buf.get(ii).copied().unwrap_or(0);
            out = (out << 7) + u64::from(b & 0x7f);
            if (b & 0x80) == 0 {
                break;
            }
            ii += 1;
        }
    }
    (ii + 1, out)
}

/// Decode a little-endian/native-endian `f32` vector from a byte slice.
#[optimize(speed)]
#[inline]
pub fn bytes_to_f32_vec(bytes: &[u8]) -> Vec<f32> {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| f32::from_ne_bytes(*chunk))
        .collect()
}

/// Read element `i` of a native-endian `f32` byte slice.
#[inline]
pub fn read_f32_at(bytes: &[u8], idx: usize) -> f32 {
    let o = idx * 4;
    f32::from_ne_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]])
}

/// Copy `f32` slice into native-endian bytes.
#[optimize(speed)]
#[inline]
pub fn f32_slice_to_bytes(floats: &[f32], out: &mut [u8]) {
    let out = &mut out[..floats.len() * 4];
    for (dst, &v) in out.as_chunks_mut::<4>().0.iter_mut().zip(floats.iter()) {
        *dst = v.to_ne_bytes();
    }
}

/// Convert `f32` slice to owned native-endian `Vec<u8>`.
#[inline]
pub fn f32_slice_to_byte_vec(floats: &[f32]) -> Vec<u8> {
    let mut out = vec![0u8; floats.len() * 4];
    f32_slice_to_bytes(floats, &mut out);
    out
}

// ============================================================================
// Vector Math (`vec1.c:486-590, 1106-1275, 2052-2090, 2363-2780, 3296, 5102)
// ============================================================================

/// `vec1DotProduct` (`vec1.c:486` scalar path).
///
/// Preserves strict left-to-right IEEE-754 summation order for C bit-parity.
#[optimize(speed)]
#[inline]
pub fn dot_product(a: &[f32], b: &[f32]) -> f32 {
    let b = &b[..a.len()];
    let mut sum = 0.0f32;
    for (&va, &vb) in a.iter().zip(b.iter()) {
        sum += va * vb;
    }
    sum
}

/// `vec1RotateVector` (`vec1.c:563`): `y = A * x` where `A` is `d x d` row-major.
#[optimize(speed)]
pub fn rotate_vector(d: usize, a_mat: &[f32], x: &[f32], y: &mut [f32]) {
    let x = &x[..d];
    for i in 0..d {
        y[i] = dot_product(&a_mat[i * d..(i + 1) * d], x);
    }
}

/// `vec1NormalizeVector` (`vec1.c:580`).
#[optimize(speed)]
pub fn normalize_vector(a_elem: &mut [f32]) {
    let f_sum = f64::from(dot_product(a_elem, a_elem));
    if f_sum == 0.0 {
        return;
    }
    let scale = 1.0 / f_sum.sqrt();
    for v in a_elem.iter_mut() {
        *v = (f64::from(*v) * scale) as f32;
    }
}

/// `vec1Sub` (`vec1.c:1106`): `out = a1 - a2`.
#[optimize(speed)]
#[inline]
pub fn sub(out: &mut [f32], a1: &[f32], a2: &[f32], n: usize) {
    let out = &mut out[..n];
    let a1 = &a1[..n];
    let a2 = &a2[..n];
    for ((dst, &v1), &v2) in out.iter_mut().zip(a1.iter()).zip(a2.iter()) {
        *dst = v1 - v2;
    }
}

/// `vec1SubInPlace` (`vec1.c:1118`): `a1 -= a2`.
#[optimize(speed)]
#[inline]
pub fn sub_in_place(a1: &mut [f32], a2: &[f32], n: usize) {
    for (v1, &v2) in a1[..n].iter_mut().zip(a2[..n].iter()) {
        *v1 -= v2;
    }
}

/// `vec1AddInPlace` (`vec1.c:2363`): `a1 += a2`.
#[optimize(speed)]
#[inline]
pub fn add_in_place(a1: &mut [f32], a2: &[f32], n: usize) {
    for (v1, &v2) in a1[..n].iter_mut().zip(a2[..n].iter()) {
        *v1 += v2;
    }
}

/// `vec1L2Dist` (`vec1.c:1127` scalar path): squared L2 distance.
///
/// Preserves strict left-to-right IEEE-754 summation order for C bit-parity.
#[optimize(speed)]
#[inline]
pub fn l2_dist(a1: &[f32], a2: &[f32]) -> f64 {
    let a2 = &a2[..a1.len()];
    let mut ret = 0.0f64;
    for (&v1, &v2) in a1.iter().zip(a2.iter()) {
        let diff = f64::from(v1 - v2);
        ret += diff * diff;
    }
    ret
}

/// Squared L2 distance reading `a2` directly from a native-endian byte slice.
#[optimize(speed)]
#[inline]
pub fn l2_dist_bytes(a1: &[f32], a2_bytes: &[u8]) -> f64 {
    let a2_chunks = &a2_bytes.as_chunks::<4>().0[..a1.len()];
    let mut ret = 0.0f64;
    for (&v1, c2) in a1.iter().zip(a2_chunks.iter()) {
        let diff = f64::from(v1 - f32::from_ne_bytes(*c2));
        ret += diff * diff;
    }
    ret
}

/// `vec1VectorNorm2` (`vec1.c:1207`).
#[inline]
pub fn vector_norm2(a1: &[f32]) -> f64 {
    f64::from(dot_product(a1, a1))
}

/// `vec1CosDist` (`vec1.c:1215` scalar path).
///
/// Preserves strict left-to-right IEEE-754 summation order for C bit-parity.
#[optimize(speed)]
#[inline]
pub fn cos_dist(a1: &[f32], a2: &[f32]) -> f64 {
    let a2 = &a2[..a1.len()];
    let mut dot = 0.0f32;
    let mut a1s = 0.0f32;
    let mut a2s = 0.0f32;
    for (&v1, &v2) in a1.iter().zip(a2.iter()) {
        dot += v1 * v2;
        a1s += v1 * v1;
        a2s += v2 * v2;
    }
    if a1s == 0.0 || a2s == 0.0 {
        return 1.0;
    }
    1.0 - (f64::from(dot) / f64::from(a1s * a2s).sqrt())
}

/// Cosine distance reading `a2` directly from a native-endian byte slice.
#[optimize(speed)]
#[inline]
pub fn cos_dist_bytes(a1: &[f32], a2_bytes: &[u8]) -> f64 {
    let a2_chunks = &a2_bytes.as_chunks::<4>().0[..a1.len()];
    let mut dot = 0.0f32;
    let mut a1s = 0.0f32;
    let mut a2s = 0.0f32;
    for (&v1, c2) in a1.iter().zip(a2_chunks.iter()) {
        let v2 = f32::from_ne_bytes(*c2);
        dot += v1 * v2;
        a1s += v1 * v1;
        a2s += v2 * v2;
    }
    if a1s == 0.0 || a2s == 0.0 {
        return 1.0;
    }
    1.0 - (f64::from(dot) / f64::from(a1s * a2s).sqrt())
}

/// `vec1VectorIsNonFinite` (`vec1.c:3296`).
#[optimize(speed)]
#[inline]
pub fn vector_is_non_finite(a_vec: &[f32]) -> bool {
    const MASK: u32 = 0x7F80_0000;
    let (chunks, rem) = a_vec.as_chunks::<8>();
    for c in chunks {
        let mut hit = 0u32;
        for &v in c {
            hit |= u32::from((v.to_bits() & MASK) == MASK);
        }
        if hit != 0 {
            return true;
        }
    }
    rem.iter().any(|&v| (v.to_bits() & MASK) == MASK)
}

/// `vec1VectorIsNonFinite` directly on native-endian bytes.
#[optimize(speed)]
#[inline]
pub fn bytes_is_non_finite(bytes: &[u8]) -> bool {
    const MASK: u32 = 0x7F80_0000;
    let (words, _) = bytes.as_chunks::<4>();
    let (chunks, rem) = words.as_chunks::<8>();
    for c in chunks {
        let mut hit = 0u32;
        for w in c {
            hit |= u32::from((u32::from_ne_bytes(*w) & MASK) == MASK);
        }
        if hit != 0 {
            return true;
        }
    }
    rem.iter().any(|w| (u32::from_ne_bytes(*w) & MASK) == MASK)
}

/// `vec1CheckVectorSize` (`vec1.c:3345`).
pub fn check_vector_size(n_byte: usize) -> std::result::Result<(), String> {
    if !n_byte.is_multiple_of(4) || !(VEC1_VECSIZE_MIN * 4..=VEC1_VECSIZE_MAX * 4).contains(&n_byte) {
        return Err(format!("invalid vector size: {n_byte} bytes"));
    }
    Ok(())
}

/// `vec1IsPow2` (`vec1.c:5102`).
#[inline]
pub fn is_pow2(n: usize) -> bool {
    n > 0 && (n & (n - 1)) == 0
}

/// `vec1WHT` (`vec1.c:5110`, trunk `fa264d4`): orthonormal Walsh-Hadamard Transform on
/// power-of-2 slice (scales by `1 / sqrt(n)`).
#[optimize(speed)]
pub fn wht(x: &mut [f32]) {
    let n = x.len();
    debug_assert!(is_pow2(n));
    let f_scale = (1.0f64 / (n as f64).sqrt()) as f32;
    let mut stride = 1usize;
    while stride < n {
        for block in x.chunks_exact_mut(stride << 1) {
            let (lo, hi) = block.split_at_mut(stride);
            for (a, b) in lo.iter_mut().zip(hi.iter_mut()) {
                let va = *a;
                let vb = *b;
                *a = va + vb;
                *b = va - vb;
            }
        }
        stride <<= 1;
    }
    for v in x.iter_mut() {
        *v *= f_scale;
    }
}

/// `vec1ApplyWHT` (`vec1.c:5128`).
pub fn apply_wht(a_vec: &mut [f32]) {
    let n_elem = a_vec.len();
    if is_pow2(n_elem) {
        wht(a_vec);
    } else {
        let mut p = 1usize;
        while (p << 1) < n_elem {
            p <<= 1;
        }
        wht(&mut a_vec[..p]);
        wht(&mut a_vec[n_elem - p..n_elem]);
    }
}

/// `vec1BestMatchSimple` (`vec1.c:2052`).
pub fn best_match_simple(
    a_codebook: &[f32],
    n_code: usize,
    a_sub: &[f32],
    n_code_elem: usize,
    pf_best: Option<&mut f64>,
) -> usize {
    let mut f_best_dist = f64::INFINITY;
    let mut i_best = 0usize;
    for ii in 0..n_code {
        let f_dist = l2_dist(
            &a_sub[..n_code_elem],
            &a_codebook[ii * n_code_elem..(ii + 1) * n_code_elem],
        );
        if f_dist < f_best_dist {
            i_best = ii;
            f_best_dist = f_dist;
        }
    }
    if let Some(p) = pf_best {
        *p += f_best_dist;
    }
    i_best
}

/// `vec1BestMatchN` (`vec1.c:2609` scalar path).
pub fn best_match_n(
    n_elem: usize,
    a_cent: &[f32],
    n_cent: usize,
    a_vec: &[&[f32]; VEC1_MULTIMATCH_NVEC],
    a_best: &mut [usize; VEC1_MULTIMATCH_NVEC],
    pf_total: Option<&mut f64>,
) {
    let mut a_dist = [f32::INFINITY; VEC1_MULTIMATCH_NVEC];
    *a_best = [0; VEC1_MULTIMATCH_NVEC];

    let mut cc = 0usize;
    while cc + VEC1_MULTIMATCH_NCENT <= n_cent {
        for ii in 0..VEC1_MULTIMATCH_NCENT {
            let cent = &a_cent[(ii + cc) * n_elem..(ii + cc + 1) * n_elem];
            for vv in 0..VEC1_MULTIMATCH_NVEC {
                let dist = l2_dist(cent, &a_vec[vv][..n_elem]) as f32;
                if dist < a_dist[vv] {
                    a_dist[vv] = dist;
                    a_best[vv] = ii + cc;
                }
            }
        }
        cc += VEC1_MULTIMATCH_NCENT;
    }
    while cc < n_cent {
        let cent = &a_cent[cc * n_elem..(cc + 1) * n_elem];
        for vv in 0..VEC1_MULTIMATCH_NVEC {
            let dist = l2_dist(&a_vec[vv][..n_elem], cent) as f32;
            if dist < a_dist[vv] {
                a_dist[vv] = dist;
                a_best[vv] = cc;
            }
        }
        cc += 1;
    }

    if let Some(total) = pf_total {
        let mut f_dist = *total;
        for &d in &a_dist {
            f_dist += f64::from(d);
        }
        *total = f_dist;
    }
}

/// `vec1BucketIsNearTie` (`vec1.c:2087`).
#[inline]
pub fn bucket_is_near_tie(f_best: f64, f_dist: f64) -> bool {
    (f_dist - f_best) <= (f_best * VEC1_BUCKET_TOLERANCE)
}

/// `vec1FloatWithinTolerance` (`vec1.c:12302`).
#[inline]
pub fn float_within_tolerance(f1: f32, f2: f32, f_tol: f32) -> bool {
    if f1 == 0.0 || f2 == 0.0 {
        return false;
    }
    if f2 > f1 {
        ((f2 - f1) / f2) <= f_tol
    } else {
        ((f1 - f2) / f1) <= f_tol
    }
}

/// `vec1CodebookTranspose` (`vec1.c:2759`).
pub fn codebook_transpose(
    a_in: &[f32],
    n_elem: usize,
    n_width: usize,
    n_k: usize,
    a_out: &mut [f32],
) {
    let n_k_aligned = (n_k / n_width) * n_width;
    let mut out_idx = 0usize;
    let mut k = 0usize;
    while k < n_k_aligned {
        for d in 0..n_elem {
            for ii in 0..n_width {
                a_out[out_idx] = a_in[(k + ii) * n_elem + d];
                out_idx += 1;
            }
        }
        k += n_width;
    }
}

/// `vec1ModelTDist` (`vec1.c:7103` transposed 8-wide PQ distance kernel).
#[optimize(speed)]
#[inline]
pub fn model_t_dist(p_in: &[f32], a_vec: &[f32], n_code_elem: usize, a_out: &mut [f32; VEC1_TRANSPOSE_WIDTH]) {
    let mut acc = [0.0f32; VEC1_TRANSPOSE_WIDTH];
    let rows = &p_in.as_chunks::<VEC1_TRANSPOSE_WIDTH>().0[..n_code_elem];
    let vec = &a_vec[..n_code_elem];
    for (&vv, row) in vec.iter().zip(rows.iter()) {
        for (a, &r) in acc.iter_mut().zip(row.iter()) {
            let diff = vv - r;
            *a += diff * diff;
        }
    }
    *a_out = acc;
}

// ============================================================================
// PRNG (`vec1.c:2094, 2134-2155`)
// ============================================================================

pub fn vec1_rand31() -> u32 {
    let mut buf = [0u8; 4];
    sqliters_types::prng::randomness(&mut buf);
    u32::from_ne_bytes(buf) & 0x7FFF_FFFF
}

pub struct Vec1Random {
    state: u64,
    inc: u64,
}

impl Vec1Random {
    pub fn init(seed: u64, id: u64) -> Self {
        let mut r = Self {
            state: 0,
            inc: (id << 1) | 1,
        };
        r.next();
        r.state = r.state.wrapping_add(seed);
        r.next();
        r
    }

    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> u32 {
        let old = self.state;
        self.state = old
            .wrapping_mul(0x5851_F42D_4C95_7F2D)
            .wrapping_add(self.inc);
        let xorshifted = (((old >> 18) ^ old) >> 27) as u32;
        let rot = (old >> 59) as u32;
        (xorshifted.rotate_right(rot)) & 0x7FFF_FFFF
    }
}

// ============================================================================
// ANN Result Heap & Sorting (`vec1.c:460-476, 595-695, 6611-6678`)
// ============================================================================

#[derive(Clone, Copy, Default, Debug)]
pub struct Vec1AnnResult {
    pub i_rowid: i64,
    pub f_dist: f64,
}

pub struct Vec1AnnHeap {
    pub a_res: Vec<Vec1AnnResult>,
    pub n_res: usize,
    pub n_max: usize,
    pub rc: Option<SqliteError>,
    pub b_streaming: bool,
    pub f_min: f64,
    _guard: membudget::MemGuard,
}

impl Default for Vec1AnnHeap {
    fn default() -> Self {
        Self {
            a_res: Vec::new(),
            n_res: 0,
            n_max: 0,
            rc: None,
            b_streaming: false,
            f_min: f64::INFINITY,
            _guard: membudget::MemGuard::none(),
        }
    }
}

impl Vec1AnnHeap {
    /// `vec1HeapInit` (`vec1.c:595`).
    pub fn init(&mut self, n_max: usize, b_streaming: bool) -> Result<()> {
        let n_alloc = if b_streaming {
            VEC1_INITIAL_STREAMING_ALLOC.max(n_max)
        } else {
            n_max
        };
        let (v, guard) = alloc_tracked_vec::<Vec1AnnResult>(n_alloc)?;
        self.a_res = v;
        self.n_res = 0;
        self.n_max = n_max;
        self.rc = None;
        self.b_streaming = b_streaming;
        self.f_min = f64::INFINITY;
        self._guard = guard;
        Ok(())
    }

    fn bubble_up(&mut self, mut idx: usize) {
        while idx > 0 {
            let parent = (idx - 1) / 2;
            if self.a_res[parent].f_dist > self.a_res[idx].f_dist {
                break;
            }
            self.a_res.swap(idx, parent);
            idx = parent;
        }
    }

    fn bubble_down(&mut self) {
        let mut idx = 0usize;
        loop {
            let left = idx * 2 + 1;
            let right = left + 1;
            let mut max_i = idx;
            if left < self.n_max && self.a_res[left].f_dist > self.a_res[max_i].f_dist {
                max_i = left;
            }
            if right < self.n_max && self.a_res[right].f_dist > self.a_res[max_i].f_dist {
                max_i = right;
            }
            if max_i == idx {
                break;
            }
            self.a_res.swap(idx, max_i);
            idx = max_i;
        }
    }

    /// `vec1HeapInsert` (`vec1.c:655`).
    pub fn insert(&mut self, i_rowid: i64, f_dist: f64) {
        if self.n_res < self.n_max {
            self.a_res[self.n_res] = Vec1AnnResult { i_rowid, f_dist };
            self.bubble_up(self.n_res);
            self.n_res += 1;
        } else if self.b_streaming {
            if self.n_res >= self.a_res.len() {
                if self.rc.is_some() {
                    return;
                }
                let n_new = self.a_res.len().saturating_mul(2).max(16);
                let n_bytes = n_new.saturating_mul(std::mem::size_of::<Vec1AnnResult>());
                match charge_bytes(n_bytes) {
                    Ok(guard) => {
                        if self.a_res.try_reserve_exact(n_new - self.a_res.len()).is_err() {
                            self.rc = Some(nomem());
                            return;
                        }
                        self.a_res.resize(n_new, Vec1AnnResult::default());
                        self._guard = guard;
                    }
                    Err(e) => {
                        self.rc = Some(e);
                        return;
                    }
                }
            }
            self.a_res[self.n_res] = Vec1AnnResult { i_rowid, f_dist };
            if f_dist < self.a_res[0].f_dist {
                self.a_res.swap(0, self.n_res);
                self.bubble_down();
            }
            self.n_res += 1;
        } else if self.n_max > 0 && f_dist < self.a_res[0].f_dist {
            self.a_res[0] = Vec1AnnResult { i_rowid, f_dist };
            self.bubble_down();
            self.f_min = self.a_res[0].f_dist;
        }
    }
}

/// Stable merge sort matching `vec1AnnResultSort` (`vec1.c:6662`).
pub fn ann_result_sort(a: &mut [Vec1AnnResult]) -> Result<()> {
    let n = a.len();
    if n > 1 {
        let (mut tmp, _guard) = alloc_tracked_vec::<Vec1AnnResult>(n)?;
        ann_merge_sort(a, &mut tmp, 0, n);
    }
    Ok(())
}

fn ann_merge_sort(a: &mut [Vec1AnnResult], tmp: &mut [Vec1AnnResult], p: usize, r: usize) {
    if r - p <= 1 {
        return;
    }
    let q = p + (r - p) / 2;
    ann_merge_sort(a, tmp, p, q);
    ann_merge_sort(a, tmp, q, r);
    let (mut i, mut j, mut k) = (p, q, p);
    while i < q && j < r {
        if a[i].f_dist <= a[j].f_dist {
            tmp[k] = a[i];
            i += 1;
        } else {
            tmp[k] = a[j];
            j += 1;
        }
        k += 1;
    }
    while i < q {
        tmp[k] = a[i];
        i += 1;
        k += 1;
    }
    while j < r {
        tmp[k] = a[j];
        j += 1;
        k += 1;
    }
    a[p..r].copy_from_slice(&tmp[p..r]);
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Vec1BucketResult {
    pub i_bucket: usize,
    pub f_dist: f32,
}

pub fn bucket_sort(a: &mut [Vec1BucketResult]) -> Result<()> {
    let n = a.len();
    if n > 1 {
        let (mut tmp, _guard) = alloc_tracked_vec::<Vec1BucketResult>(n)?;
        bucket_merge_sort(a, &mut tmp, 0, n);
    }
    Ok(())
}

fn bucket_merge_sort(a: &mut [Vec1BucketResult], tmp: &mut [Vec1BucketResult], p: usize, r: usize) {
    if r - p <= 1 {
        return;
    }
    let q = p + (r - p) / 2;
    bucket_merge_sort(a, tmp, p, q);
    bucket_merge_sort(a, tmp, q, r);
    let (mut i, mut j, mut k) = (p, q, p);
    while i < q && j < r {
        if a[i].f_dist <= a[j].f_dist {
            tmp[k] = a[i];
            i += 1;
        } else {
            tmp[k] = a[j];
            j += 1;
        }
        k += 1;
    }
    while i < q {
        tmp[k] = a[i];
        i += 1;
        k += 1;
    }
    while j < r {
        tmp[k] = a[j];
        j += 1;
        k += 1;
    }
    a[p..r].copy_from_slice(&tmp[p..r]);
}

fn bucket_partition(arr: &mut [Vec1BucketResult], left: usize, right: usize) -> usize {
    let pivot = arr[right].f_dist;
    let mut small = left;
    for ii in left..right {
        if arr[ii].f_dist < pivot {
            arr.swap(small, ii);
            small += 1;
        }
    }
    arr.swap(small, right);
    small
}

/// `vec1BucketSelect` (`vec1.c:6956`).
pub fn bucket_select(arr: &mut [Vec1BucketResult], k: usize) {
    let mut left = 0usize;
    let mut right = arr.len() - 1;
    loop {
        let pivot = bucket_partition(arr, left, right);
        if pivot == k {
            return;
        } else if pivot > k {
            right = pivot - 1;
        } else {
            left = pivot + 1;
        }
    }
}

// ============================================================================
// Model Header & Decoded Model (`vec1.c:336-448, 5318-5430, 6776, 7045-7340, 8255)
// ============================================================================

#[derive(Clone, Copy, Default, Debug)]
pub struct Vec1ModelHeader {
    pub i_version: u32,
    pub flags: u32,
    pub n_elem: u32,
    pub n_codebook: u32,
    pub n_bucket: u32,
    pub e_distance: u32,
}

impl Vec1ModelHeader {
    /// `vec1HeaderWrite` (`vec1.c:408`).
    pub fn write(
        buf: &mut [u8],
        flags: u32,
        n_elem: u32,
        n_codebook: u32,
        n_bucket: u32,
        e_distance: u32,
    ) {
        let e_hdr_version = if (flags & VEC1_MODEL_BITQUANT) != 0 {
            VEC1_HEADER_VERSION_BIN
        } else {
            VEC1_HEADER_VERSION
        };
        put_u32(&mut buf[0..4], e_hdr_version);
        put_u32(&mut buf[4..8], flags);
        put_u32(&mut buf[8..12], n_elem);
        put_u32(&mut buf[12..16], n_codebook);
        put_u32(&mut buf[16..20], n_bucket);
        put_u32(&mut buf[20..24], e_distance);
    }

    /// `vec1HeaderRead` (`vec1.c:442`).
    pub fn read(buf: &[u8]) -> Self {
        Self {
            i_version: get_u32(&buf[0..4]),
            flags: get_u32(&buf[4..8]),
            n_elem: get_u32(&buf[8..12]),
            n_codebook: get_u32(&buf[12..16]),
            n_bucket: get_u32(&buf[16..20]),
            e_distance: get_u32(&buf[20..24]),
        }
    }
}

/// Decoded model held in memory (`Vec1Model`, `vec1.c:5318`).
pub struct Vec1Model {
    pub hdr: Vec1ModelHeader,
    pub a_model: Vec<f32>,
    pub a_centroid: Vec<f32>,
    pub a_rotation: Vec<f32>,
    pub n_code_elem: usize,
    pub a_model_t: Vec<f32>,
    _guard_blob: membudget::MemGuard,
    _guard_t: membudget::MemGuard,
}

impl Default for Vec1Model {
    fn default() -> Self {
        Self {
            hdr: Vec1ModelHeader {
                e_distance: VEC1_DISTANCE_L2,
                ..Vec1ModelHeader::default()
            },
            a_model: Vec::new(),
            a_centroid: Vec::new(),
            a_rotation: Vec::new(),
            n_code_elem: 0,
            a_model_t: Vec::new(),
            _guard_blob: membudget::MemGuard::none(),
            _guard_t: membudget::MemGuard::none(),
        }
    }
}

impl Vec1Model {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// `vec1EncodedVectorSize` (`vec1.c:6547`).
    #[inline]
    pub fn encoded_vector_size(&self) -> usize {
        let mut ret = self.hdr.n_codebook as usize;
        if (self.hdr.flags & VEC1_MODEL_BITQUANT) != 0 {
            ret += 4;
        }
        ret
    }

    /// `vec1ModelIsFlat` (`vec1.c:8927`).
    #[inline]
    pub fn is_flat(&self) -> bool {
        (self.hdr.flags & VEC1_MODEL_INDEX) != 0 && self.hdr.n_codebook == 0
    }

    /// `vec1TransformRequired` (`vec1.c:7075`).
    #[inline]
    pub fn transform_required(&self) -> bool {
        (self.hdr.flags & (VEC1_MODEL_ROTATE | VEC1_MODEL_WHT)) != 0
            || self.hdr.e_distance == VEC1_DISTANCE_COS
    }

    /// `vec1DecodeModel` (`vec1.c:5334`).
    pub fn decode(blob: &[u8]) -> Result<Self> {
        let n_byte = blob.len();
        if n_byte < VEC1_HEADER_SIZE {
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("vec1: model too small - {n_byte} bytes"),
            ));
        }
        let hdr = Vec1ModelHeader::read(blob);
        if hdr.i_version != VEC1_HEADER_VERSION && hdr.i_version != VEC1_HEADER_VERSION_BIN {
            if hdr.i_version < VEC1_HEADER_VERSION_BIN {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "vec1: unrecognized model version",
                ));
            }
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!(
                    "vec1: unsupported model version - require vec1 {}.{}",
                    hdr.i_version / 1000,
                    hdr.i_version % 1000
                ),
            ));
        }

        // vec1.c:5338-5349 (trunk 138ab56): vec1ModelIsCorrupt()
        if hdr.n_elem as usize > VEC1_VECSIZE_MAX
            || hdr.n_bucket as usize > VEC1_MAX_BUCKET as usize
            || hdr.n_codebook > hdr.n_elem
            || ((hdr.flags & VEC1_MODEL_RESIDUAL) != 0 && hdr.n_bucket == 0)
            || ((hdr.flags & VEC1_MODEL_ROTATE) != 0 && (hdr.flags & VEC1_MODEL_WHT) != 0)
            || (hdr.n_elem == 0 && hdr.n_bucket > 0)
        {
            return Err(SqliteError::new(ErrorCode::Error, "vec1: model is corrupt"));
        }

        let n_codebook = hdr.n_codebook as usize;
        let n_elem = hdr.n_elem as usize;
        let n_bucket = hdr.n_bucket as usize;
        let mut csr = VEC1_HEADER_SIZE;
        let n_code_elem: usize;
        let mut model_range: Option<(usize, usize)> = None;

        if (hdr.flags & VEC1_MODEL_BITQUANT) != 0 {
            if n_codebook > 0 && n_elem.div_ceil(8) == n_codebook {
                n_code_elem = 8;
            } else if n_codebook > 0 && n_elem.div_ceil(16) == n_codebook {
                n_code_elem = 16;
            } else {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "vec1: unrecognized bq codesize",
                ));
            }
        } else if n_codebook > 0 {
            n_code_elem = n_elem.div_ceil(n_codebook);
            if (n_codebook - 1) * n_code_elem >= n_elem {
                return Err(SqliteError::new(ErrorCode::Error, "vec1: model is corrupt"));
            }
            let sz = n_codebook * n_code_elem * VEC1_PQ_CODEBOOK_SZ * 4;
            model_range = Some((csr, csr + sz));
            csr += sz;
        } else {
            n_code_elem = 0;
        }

        let centroid_range = if n_bucket > 0 {
            let sz = n_elem * n_bucket * 4;
            let r = (csr, csr + sz);
            csr += sz;
            Some(r)
        } else {
            None
        };

        let rotation_range = if (hdr.flags & VEC1_MODEL_ROTATE) != 0 {
            let sz = n_elem * n_elem * 4;
            let r = (csr, csr + sz);
            csr += sz;
            Some(r)
        } else {
            None
        };

        if csr != n_byte {
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("vec1: model size mismatch: have {n_byte}, expected {csr}"),
            ));
        }

        let guard_blob = charge_bytes(n_byte)?;
        let a_model = match model_range {
            Some((s, e)) => bytes_to_f32_vec(&blob[s..e]),
            None => Vec::new(),
        };
        let a_centroid = match centroid_range {
            Some((s, e)) => bytes_to_f32_vec(&blob[s..e]),
            None => Vec::new(),
        };
        let a_rotation = match rotation_range {
            Some((s, e)) => bytes_to_f32_vec(&blob[s..e]),
            None => Vec::new(),
        };

        Ok(Self {
            hdr,
            a_model,
            a_centroid,
            a_rotation,
            n_code_elem,
            a_model_t: Vec::new(),
            _guard_blob: guard_blob,
            _guard_t: membudget::MemGuard::none(),
        })
    }

    /// `vec1ModelTransform` (`vec1.c:6776`): build transposed PQ codebooks `a_model_t`.
    pub fn build_transposed_model(&mut self) -> Result<()> {
        if self.a_model.is_empty() {
            return Ok(());
        }
        let n_codebook = self.hdr.n_codebook as usize;
        let n_code_elem = self.n_code_elem;
        let total = n_codebook * n_code_elem * VEC1_PQ_CODEBOOK_SZ;
        let (mut out, guard) = alloc_tracked_vec::<f32>(total)?;
        for m in 0..n_codebook {
            let off = m * n_code_elem * VEC1_PQ_CODEBOOK_SZ;
            codebook_transpose(
                &self.a_model[off..off + n_code_elem * VEC1_PQ_CODEBOOK_SZ],
                n_code_elem,
                VEC1_TRANSPOSE_WIDTH,
                VEC1_PQ_CODEBOOK_SZ,
                &mut out[off..off + n_code_elem * VEC1_PQ_CODEBOOK_SZ],
            );
        }
        self.a_model_t = out;
        self._guard_t = guard;
        Ok(())
    }

    /// `vec1TransformInputVector` (`vec1.c:7035`): transforms `a_input` into `a_tmp`
    /// if transformation or padding is needed; returns `true` if `a_tmp` holds the result,
    /// `false` if `a_input` should be used directly.
    pub fn transform_input_vector(&self, a_tmp: &mut [f32], a_input: &[f32]) -> bool {
        let n_elem = self.hdr.n_elem as usize;
        if (self.hdr.flags & VEC1_MODEL_ROTATE) != 0 {
            rotate_vector(n_elem, &self.a_rotation, a_input, a_tmp);
            if self.hdr.e_distance == VEC1_DISTANCE_COS {
                normalize_vector(&mut a_tmp[..n_elem]);
            }
            // Zero any padding past n_elem
            for v in a_tmp.iter_mut().skip(n_elem) {
                *v = 0.0;
            }
            true
        } else {
            let n_codebook = self.hdr.n_codebook as usize;
            if (self.hdr.flags & VEC1_MODEL_WHT) != 0
                || self.hdr.e_distance == VEC1_DISTANCE_COS
                || (n_codebook > 0 && n_codebook * self.n_code_elem != n_elem)
            {
                a_tmp[..n_elem].copy_from_slice(&a_input[..n_elem]);
                for v in a_tmp.iter_mut().skip(n_elem) {
                    *v = 0.0;
                }
                if self.hdr.e_distance == VEC1_DISTANCE_COS {
                    normalize_vector(&mut a_tmp[..n_elem]);
                }
                if (self.hdr.flags & VEC1_MODEL_WHT) != 0 {
                    apply_wht(&mut a_tmp[..n_elem]);
                }
                true
            } else {
                false
            }
        }
    }

    /// `vec1EncodeVectorBit` (`vec1.c:8255`).
    pub fn encode_vector_bit(&self, a_vec: &[f32], a_code: &mut [u8]) {
        let n_elem = self.hdr.n_elem as usize;
        let norm = (vector_norm2(&a_vec[..n_elem]) as f32).sqrt();
        a_code[0..4].copy_from_slice(&norm.to_ne_bytes());
        let mut out_idx = 4usize;
        let mut ii = 0usize;
        while ii < n_elem {
            let mut v = 0u8;
            if self.n_code_elem == 8 {
                for jj in 0..8 {
                    let val = a_vec.get(ii + jj).copied().unwrap_or(0.0);
                    if val > 0.0 {
                        v |= 1 << jj;
                    }
                }
            } else {
                for jj in 0..8 {
                    let v0 = a_vec.get(ii + jj * 2).copied().unwrap_or(0.0);
                    let v1 = a_vec.get(ii + jj * 2 + 1).copied().unwrap_or(0.0);
                    if (v0 + v1) > 0.0 {
                        v |= 1 << jj;
                    }
                }
            }
            a_code[out_idx] = v;
            out_idx += 1;
            ii += self.n_code_elem;
        }
    }

    /// `vec1EncodeVectorPQ` (`vec1.c:8293`).
    pub fn encode_vector_pq(&self, a_vec: &[f32], a_code: &mut [u8]) {
        let n_codebook = self.hdr.n_codebook as usize;
        let n_code_elem = self.n_code_elem;
        let mut in_off = 0usize;
        let mut a_acc = [0.0f32; VEC1_TRANSPOSE_WIDTH];
        for m in 0..n_codebook {
            let mut f_best_dist = f32::INFINITY;
            let mut best_code = 0u8;
            let mut k = 0usize;
            while k < VEC1_PQ_CODEBOOK_SZ {
                model_t_dist(
                    &self.a_model_t[in_off..],
                    &a_vec[m * n_code_elem..],
                    n_code_elem,
                    &mut a_acc,
                );
                in_off += VEC1_TRANSPOSE_WIDTH * n_code_elem;
                for (ii, &acc) in a_acc.iter().enumerate() {
                    if acc < f_best_dist {
                        f_best_dist = acc;
                        best_code = (k + ii) as u8;
                    }
                }
                k += VEC1_TRANSPOSE_WIDTH;
            }
            a_code[m] = best_code;
        }
    }

    /// `vec1EncodeVector` (`vec1.c:8320`).
    pub fn encode_vector(&self, a_vec: &[f32], a_code: &mut [u8]) {
        if (self.hdr.flags & VEC1_MODEL_BITQUANT) != 0 {
            self.encode_vector_bit(a_vec, a_code);
        } else {
            self.encode_vector_pq(a_vec, a_code);
        }
    }

    /// `vec1DecodeVector` (`vec1.c:8338`).
    pub fn decode_vector(&self, a_code: &[u8], a_vec: &mut [f32]) {
        let n_elem = self.hdr.n_elem as usize;
        if (self.hdr.flags & VEC1_MODEL_BITQUANT) != 0 {
            let f_norm = f32::from_ne_bytes([a_code[0], a_code[1], a_code[2], a_code[3]]);
            let f_val = (f64::from(f_norm * f_norm) / n_elem as f64).sqrt() as f32;
            for (ii, out) in a_vec[..n_elem].iter_mut().enumerate() {
                let bit = if self.n_code_elem == 8 {
                    (a_code[4 + (ii / 8)] & (1 << (ii % 8))) != 0
                } else {
                    (a_code[4 + (ii / 16)] & (1 << ((ii / 2) % 8))) != 0
                };
                *out = if bit { f_val } else { -f_val };
            }
        } else {
            let n_codebook = self.hdr.n_codebook as usize;
            for ii in 0..n_codebook {
                let off = (ii * VEC1_PQ_CODEBOOK_SZ + usize::from(a_code[ii])) * self.n_code_elem;
                let n_copy = self.n_code_elem.min(n_elem - ii * self.n_code_elem);
                a_vec[ii * self.n_code_elem..ii * self.n_code_elem + n_copy]
                    .copy_from_slice(&self.a_model[off..off + n_copy]);
            }
        }
    }

    /// `vec1QuantizeVector` (`vec1.c:10525`).
    pub fn quantize_vector(
        &self,
        a_tmp: &mut [f32],
        a_vector: &[f32],
        a_code: &mut [u8],
    ) -> usize {
        let n_bucket = self.hdr.n_bucket as usize;
        let n_elem = self.hdr.n_elem as usize;
        let used_tmp = self.transform_input_vector(a_tmp, a_vector);
        let mut i_bucket = 0usize;
        if n_bucket > 0 {
            let v_slice: &[f32] = if used_tmp { a_tmp } else { a_vector };
            i_bucket = best_match_simple(&self.a_centroid, n_bucket, v_slice, n_elem, None);
            if self.hdr.n_codebook > 0 && (self.hdr.flags & VEC1_MODEL_RESIDUAL) != 0 {
                let cent = &self.a_centroid[i_bucket * n_elem..(i_bucket + 1) * n_elem];
                if used_tmp {
                    sub_in_place(a_tmp, cent, n_elem);
                } else {
                    sub(a_tmp, a_vector, cent, n_elem);
                    for v in a_tmp.iter_mut().skip(n_elem) {
                        *v = 0.0;
                    }
                }
                self.encode_vector(a_tmp, a_code);
                return i_bucket;
            }
        }
        if self.hdr.n_codebook > 0 {
            let v_slice: &[f32] = if used_tmp { a_tmp } else { a_vector };
            self.encode_vector(v_slice, a_code);
        }
        i_bucket
    }

    /// `vec1PQLUTBuild` (`vec1.c:7225`).
    #[optimize(speed)]
    pub fn pq_lut_build(&self, a_vec: &[f32], a_dist: &mut [f32]) {
        let n_codebook = self.hdr.n_codebook as usize;
        let n_code_elem = self.n_code_elem;
        let mut in_off = 0usize;
        let mut block = [0.0f32; VEC1_TRANSPOSE_WIDTH];
        for m in 0..n_codebook {
            let sub = &a_vec[m * n_code_elem..];
            let mut k = 0usize;
            while k < VEC1_PQ_CODEBOOK_SZ {
                model_t_dist(
                    &self.a_model_t[in_off..],
                    sub,
                    n_code_elem,
                    &mut block,
                );
                let out_off = m * VEC1_PQ_CODEBOOK_SZ + k;
                a_dist[out_off..out_off + VEC1_TRANSPOSE_WIDTH].copy_from_slice(&block);
                in_off += VEC1_TRANSPOSE_WIDTH * n_code_elem;
                k += VEC1_TRANSPOSE_WIDTH;
            }
        }
    }

    /// `vec1BinaryQuantLUTBuild` (`vec1.c:7262`).
    #[optimize(speed)]
    pub fn binary_quant_lut_build(&self, n_vec: usize, a_vec: &[f32], a_dist: &mut [f32]) {
        let n_codebook = self.hdr.n_codebook as usize;
        let n_code_elem = self.n_code_elem;
        let c = 1.0f32 / (n_vec as f64).sqrt() as f32;
        for m in 0..n_codebook {
            let mut a_zero = [0.0f32; 8];
            let a_lut = &mut a_dist[m * 256..(m + 1) * 256];
            let base = m * n_code_elem;
            a_lut[0] = 0.0;
            if n_code_elem == 8 {
                for (ii, z) in a_zero.iter_mut().enumerate() {
                    let v = a_vec.get(base + ii).copied().unwrap_or(0.0);
                    *z = v * c;
                    a_lut[0] -= *z;
                }
            } else {
                for (ii, z) in a_zero.iter_mut().enumerate() {
                    let v0 = a_vec.get(base + ii * 2).copied().unwrap_or(0.0);
                    let v1 = a_vec.get(base + ii * 2 + 1).copied().unwrap_or(0.0);
                    *z = (v0 + v1) * c;
                    a_lut[0] -= *z;
                }
            }
            let mut i_next = 1usize;
            for &z in &a_zero {
                let add = 2.0 * z;
                let (src, dst) = a_lut.split_at_mut(i_next);
                for (d, &s) in dst[..i_next].iter_mut().zip(src.iter()) {
                    *d = s + add;
                }
                i_next += i_next;
            }
        }
    }
}
