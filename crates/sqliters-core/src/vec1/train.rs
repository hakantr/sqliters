//! `vec1_train()` aggregate: K-means++/||, Lloyd's iterations, Product Quantization,
//! OPQ (covariance + blocked parallel Jacobi SVD + rotation), Binary Quantization,
//! Walsh-Hadamard Transform, and model blob serialization (`sqlite/ext/vec1/vec1.c:1970-5317`).
#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};

use sqliters_types::{ErrorCode, Result, RuntimeValue, SqliteError, Value, membudget};

use crate::execution_context::WindowAggregateInstance;
use crate::{ScopedScalarSql, StepResult};

use super::math::{
    VEC1_COVAR_NVEC, VEC1_DISTANCE_COS, VEC1_HEADER_SIZE, VEC1_MAX_BUCKET, VEC1_MAX_CODESIZE,
    VEC1_MAX_NOPQ_ROUND, VEC1_MAX_NTHREAD, VEC1_MIN_BUCKET, VEC1_MIN_CODESIZE, VEC1_MIN_NOPQ_ROUND,
    VEC1_MODEL_BITQUANT, VEC1_MODEL_INDEX, VEC1_MODEL_RESIDUAL, VEC1_MODEL_ROTATE, VEC1_MODEL_WHT,
    VEC1_MULTIMATCH_NVEC, VEC1_PQ_CODEBOOK_SZ, VEC1_PQ_KMEANS_NITER, VEC1_PQ_KMEANS_STOPVAL,
    VEC1_PQ_TRAINING_SET_MIN, VEC1_QUANTIZE_BQ, VEC1_QUANTIZE_NONE, VEC1_QUANTIZE_OPQ,
    VEC1_QUANTIZE_PQ, VEC1_TRAINING_DEFAULT_DISTANCE, VEC1_TRAINING_DEFAULT_NBUCKET,
    VEC1_TRAINING_DEFAULT_NOPQ_ROUND, VEC1_TRAINING_DEFAULT_RESIDUAL,
    VEC1_TRAINING_DEFAULT_SVD_VERIFY, VEC1_TRAINING_SZCHUNK, Vec1ModelHeader, Vec1Random,
    add_in_place, alloc_tracked_vec, apply_wht, best_match_n, best_match_simple,
    bytes_is_non_finite, charge_bytes, check_vector_size, f32_slice_to_bytes, l2_dist,
    nomem, normalize_vector, rotate_vector, sub_in_place, vec1_rand31,
};
use super::{
    JsonCfgEntry, Vec1TabList, config_bool, config_distance, config_enum, config_int,
    config_quantizer, hardware_timer, parse_json_config_scoped,
};

const VEC1_TRAINING_TOTAL: usize = 0;
const VEC1_TRAINING_ROT_CODEBOOKS: usize = 1;
const VEC1_TRAINING_ROT_COVARIANCE: usize = 2;
const VEC1_TRAINING_ROT_JACOBI: usize = 3;
const VEC1_TRAINING_ROT_VECTORS: usize = 4;
const VEC1_TRAINING_COARSE_INIT: usize = 5;
const VEC1_TRAINING_COARSE_KMEANS: usize = 6;
const VEC1_TRAINING_RESIDUALS: usize = 7;
const VEC1_TRAINING_CODEBOOKS: usize = 8;
const VEC1_TRAINING_NTIMER: usize = 9;

const VEC1_TRAINING_WORK_OPQ: i32 = 2;
const VEC1_TRAINING_WORK_COARSE1: i32 = 1;
const VEC1_TRAINING_WORK_COARSE2: i32 = 1;
const VEC1_TRAINING_WORK_CODEBOOKS: i32 = 1;

// ============================================================================
// Chunked Training Vector Storage (`Vec1TrainVectors`, `vec1.c:1973`)
// ============================================================================

struct TrainChunk {
    data: Vec<f32>,
    _guard: membudget::MemGuard,
}

pub struct TrainVectors {
    pub n_elem: usize,
    pub n_vec: usize,
    pub n_vec_per_chunk: usize,
    chunks: Vec<TrainChunk>,
}

impl TrainVectors {
    fn new(n_elem: usize) -> Self {
        let n_vec_per_chunk = (VEC1_TRAINING_SZCHUNK / (n_elem * 4)).max(1);
        Self {
            n_elem,
            n_vec: 0,
            n_vec_per_chunk,
            chunks: Vec::new(),
        }
    }

    fn alloc_full(n_elem: usize, n_vec: usize) -> Result<Self> {
        let n_vec_per_chunk = (VEC1_TRAINING_SZCHUNK / (n_elem * 4)).max(1);
        let n_chunk = n_vec.div_ceil(n_vec_per_chunk);
        let mut chunks = Vec::with_capacity(n_chunk);
        for ii in 0..n_chunk {
            let count = (n_vec - ii * n_vec_per_chunk).min(n_vec_per_chunk);
            let (data, guard) = alloc_tracked_vec::<f32>(count * n_elem)?;
            chunks.push(TrainChunk {
                data,
                _guard: guard,
            });
        }
        Ok(Self {
            n_elem,
            n_vec,
            n_vec_per_chunk,
            chunks,
        })
    }

    fn push_bytes(&mut self, bytes: &[u8]) -> Result<()> {
        let i_chunk = self.n_vec / self.n_vec_per_chunk;
        let i_in_chunk = self.n_vec % self.n_vec_per_chunk;
        if i_chunk >= self.chunks.len() {
            // Grow lazily: start at 1024 vectors (or n_vec_per_chunk if smaller) and double up to n_vec_per_chunk
            let initial_vecs = self.n_vec_per_chunk.clamp(1, 1024);
            let (data, guard) = alloc_tracked_vec::<f32>(initial_vecs * self.n_elem)?;
            self.chunks.push(TrainChunk {
                data,
                _guard: guard,
            });
        }
        let chunk = &mut self.chunks[i_chunk];
        let needed_floats = (i_in_chunk + 1) * self.n_elem;
        if needed_floats > chunk.data.len() {
            let mut new_vecs = (chunk.data.len() / self.n_elem).saturating_mul(2).max(1);
            if new_vecs > self.n_vec_per_chunk {
                new_vecs = self.n_vec_per_chunk;
            }
            let new_floats = new_vecs * self.n_elem;
            let guard = charge_bytes(new_floats * 4)?;
            let mut new_data = Vec::new();
            new_data
                .try_reserve_exact(new_floats)
                .map_err(|_| nomem())?;
            new_data.extend_from_slice(&chunk.data);
            new_data.resize(new_floats, 0.0);
            chunk.data = new_data;
            chunk._guard = guard;
        }
        let off = i_in_chunk * self.n_elem;
        for (j, b) in bytes.as_chunks::<4>().0.iter().enumerate() {
            chunk.data[off + j] = f32::from_ne_bytes(*b);
        }
        self.n_vec += 1;
        Ok(())
    }

    fn deep_copy(&self) -> Result<Self> {
        let mut out = Self::alloc_full(self.n_elem, self.n_vec)?;
        for i in 0..self.n_vec {
            let src = self.get(i);
            out.get_mut(i).copy_from_slice(src);
        }
        Ok(out)
    }

    #[inline]
    pub fn get(&self, i_vec: usize) -> &[f32] {
        let c = i_vec / self.n_vec_per_chunk;
        let off = (i_vec % self.n_vec_per_chunk) * self.n_elem;
        &self.chunks[c].data[off..off + self.n_elem]
    }

    #[inline]
    pub fn get_mut(&mut self, i_vec: usize) -> &mut [f32] {
        let c = i_vec / self.n_vec_per_chunk;
        let off = (i_vec % self.n_vec_per_chunk) * self.n_elem;
        &mut self.chunks[c].data[off..off + self.n_elem]
    }
}

// ============================================================================
// K-Means++ / K-Means|| & Lloyd's Iterations (`vec1.c:2158-3020`)
// ============================================================================

/// `vec1KMeansPlusPlus` / `vec1KMeansInitOne` (`vec1.c:2220-2355`).
fn kmeans_plus_plus(
    p_vec: &TrainVectors,
    n_thread: usize,
    n_k: usize,
    a_out: &mut [f32],
) -> Result<()> {
    let n_per_round = 8usize;
    let n_tail = 32usize;
    let n_elem = p_vec.n_elem;
    let n_vec = p_vec.n_vec;
    let n_job = n_thread.max(1).min(n_vec.max(1));

    let mut rnd = Vec1Random::init(u64::from(vec1_rand31()), 0);
    let (mut a_min, _g_min) = alloc_tracked_vec::<f32>(n_vec)?;

    // First centroid selected uniformly at random
    let first_idx = (rnd.next() as usize) % n_vec;
    a_out[..n_elem].copy_from_slice(p_vec.get(first_idx));
    let mut n_centroid = 1usize;
    let mut n_new_centroid = 1usize;

    while n_centroid < n_k {
        let i_first_new = n_centroid - n_new_centroid;
        let f_total_min: f64 = if n_job <= 1 {
            let mut total = 0.0f64;
            for (ii, min_slot) in a_min.iter_mut().enumerate().take(n_vec) {
                let vec = p_vec.get(ii);
                for jj in i_first_new..n_centroid {
                    let cent = &a_out[jj * n_elem..(jj + 1) * n_elem];
                    let dist = l2_dist(vec, cent) as f32;
                    if jj == 0 || dist < *min_slot {
                        *min_slot = dist;
                    }
                }
                total += f64::from(*min_slot);
            }
            total
        } else {
            let cent_slice: &[f32] = &a_out[..n_centroid * n_elem];
            let chunk_size = n_vec.div_ceil(n_job);
            std::thread::scope(|s| {
                let mut handles = Vec::with_capacity(n_job);
                for (job_idx, min_chunk) in a_min.chunks_mut(chunk_size).enumerate() {
                    let i_first = job_idx * chunk_size;
                    handles.push(s.spawn(move || {
                        let mut partial = 0.0f64;
                        for (local_i, min_slot) in min_chunk.iter_mut().enumerate() {
                            let vec = p_vec.get(i_first + local_i);
                            for jj in i_first_new..n_centroid {
                                let cent = &cent_slice[jj * n_elem..(jj + 1) * n_elem];
                                let dist = l2_dist(vec, cent) as f32;
                                if jj == 0 || dist < *min_slot {
                                    *min_slot = dist;
                                }
                            }
                            partial += f64::from(*min_slot);
                        }
                        partial
                    }));
                }
                let mut total = 0.0f64;
                for h in handles {
                    total += h.join().unwrap_or(0.0);
                }
                total
            })
        };

        if (n_k - n_centroid) <= n_tail {
            n_new_centroid = 1;
        } else {
            n_new_centroid = n_per_round.min(n_k - n_tail - n_centroid);
        }

        if n_new_centroid == 1 {
            let mut f_target = ((f_total_min * f64::from(rnd.next())) / f64::from(0x7FFF_FFFFu32)) as f32;
            let mut chosen = n_vec - 1;
            for (vv, &m) in a_min.iter().enumerate().take(n_vec - 1) {
                f_target -= m;
                if f_target <= 0.0 {
                    chosen = vv;
                    break;
                }
            }
            a_out[n_centroid * n_elem..(n_centroid + 1) * n_elem].copy_from_slice(p_vec.get(chosen));
            n_centroid += 1;
        } else {
            let mut vv = (rnd.next() as usize) % n_vec;
            for _ in 0..n_new_centroid {
                loop {
                    let i_rnd = rnd.next();
                    let f_rnd = (f64::from(i_rnd) * f_total_min) / f64::from(0x7FFF_FFFFu32);
                    if f_rnd <= f64::from(a_min[vv]) * (n_new_centroid as f64) {
                        break;
                    }
                    vv = (vv + 1) % n_vec;
                }
                a_out[n_centroid * n_elem..(n_centroid + 1) * n_elem].copy_from_slice(p_vec.get(vv));
                n_centroid += 1;
            }
        }
    }

    Ok(())
}

fn lloyds_range(
    p_vec: &TrainVectors,
    i_first: usize,
    i_eof: usize,
    n_k: usize,
    a_centroid: &[f32],
    a_sum: &mut [f32],
    a_count: &mut [i64],
) -> f64 {
    let n_elem = p_vec.n_elem;
    a_sum.fill(0.0);
    a_count.fill(0);
    let mut f_total = 0.0f64;

    let mut ii = i_first;
    while ii + VEC1_MULTIMATCH_NVEC <= i_eof {
        let a_vec: [&[f32]; VEC1_MULTIMATCH_NVEC] = [
            p_vec.get(ii),
            p_vec.get(ii + 1),
            p_vec.get(ii + 2),
            p_vec.get(ii + 3),
        ];
        let mut a_best = [0usize; VEC1_MULTIMATCH_NVEC];
        best_match_n(n_elem, a_centroid, n_k, &a_vec, &mut a_best, Some(&mut f_total));
        for vv in 0..VEC1_MULTIMATCH_NVEC {
            let ib = a_best[vv];
            a_count[ib] += 1;
            add_in_place(&mut a_sum[ib * n_elem..(ib + 1) * n_elem], a_vec[vv], n_elem);
        }
        ii += VEC1_MULTIMATCH_NVEC;
    }

    while ii < i_eof {
        let a_sub = p_vec.get(ii);
        let ib = best_match_simple(a_centroid, n_k, a_sub, n_elem, Some(&mut f_total));
        a_count[ib] += 1;
        add_in_place(&mut a_sum[ib * n_elem..(ib + 1) * n_elem], a_sub, n_elem);
        ii += 1;
    }

    f_total
}

/// `vec1Ann1KMeans` (`vec1.c:2819`).
fn ann1_kmeans(
    mut logger: Option<(&mut Vec1TrainAgg, &mut Option<&mut dyn ScopedScalarSql>)>,
    p_vec: &TrainVectors,
    n_thread: usize,
    n_k: usize,
    a_code: &mut [f32],
) -> Result<()> {
    let n_elem = p_vec.n_elem;
    let n_jobs = n_thread.max(1);

    let (mut sums_all, _g_sum) = alloc_tracked_vec::<f32>(n_jobs * n_k * n_elem)?;
    let (mut counts_all, _g_cnt) = alloc_tracked_vec::<i64>(n_jobs * n_k)?;

    if let Some((ref mut agg, ref mut sql)) = logger {
        agg.start_timer(VEC1_TRAINING_COARSE_INIT);
        agg.log(sql, "k-means++ initalization for coarse quant")?;
    }

    kmeans_plus_plus(p_vec, n_jobs, n_k, a_code)?;

    if let Some((ref mut agg, ref mut sql)) = logger {
        agg.end_timer(VEC1_TRAINING_COARSE_INIT);
        agg.n_completed_work += VEC1_TRAINING_WORK_COARSE1;
        agg.start_timer(VEC1_TRAINING_COARSE_KMEANS);
        agg.log(sql, "k-means iterations for coarse quant")?;
    }

    let mut f_prev_total = 0.0f64;
    let sum_stride = n_k * n_elem;
    for i_iter in 0..VEC1_PQ_KMEANS_NITER {
        let f_total: f64 = if n_jobs <= 1 {
            lloyds_range(
                p_vec,
                0,
                p_vec.n_vec,
                n_k,
                a_code,
                &mut sums_all[..sum_stride],
                &mut counts_all[..n_k],
            )
        } else {
            let centroids_ref: &[f32] = a_code;
            let n_vec = p_vec.n_vec;
            std::thread::scope(|s| {
                let mut handles = Vec::with_capacity(n_jobs);
                let mut sum_rest = sums_all.as_mut_slice();
                let mut cnt_rest = counts_all.as_mut_slice();
                let mut i_first = 0usize;
                for i_job in 0..n_jobs {
                    let i_eof = i_first + (n_vec - i_first) / (n_jobs - i_job);
                    let (s_part, s_next) = sum_rest.split_at_mut(sum_stride);
                    let (c_part, c_next) = cnt_rest.split_at_mut(n_k);
                    sum_rest = s_next;
                    cnt_rest = c_next;
                    handles.push(s.spawn(move || {
                        lloyds_range(p_vec, i_first, i_eof, n_k, centroids_ref, s_part, c_part)
                    }));
                    i_first = i_eof;
                }
                let mut total = 0.0f64;
                for h in handles {
                    total += h.join().unwrap_or(0.0);
                }
                total
            })
        };

        if n_jobs > 1 {
            let (s0, s_rest) = sums_all.split_at_mut(sum_stride);
            let (c0, c_rest) = counts_all.split_at_mut(n_k);
            for ii in 1..n_jobs {
                let ci = &c_rest[(ii - 1) * n_k..ii * n_k];
                for jj in 0..n_k {
                    c0[jj] += ci[jj];
                }
                let si = &s_rest[(ii - 1) * sum_stride..ii * sum_stride];
                add_in_place(s0, si, sum_stride);
            }
        }

        let a_count = &counts_all[..n_k];
        let a_sum = &sums_all[..sum_stride];
        for (ii, &cnt) in a_count.iter().enumerate() {
            if cnt > 0 {
                let inv = cnt as f32;
                for i_elem in 0..n_elem {
                    let idx = ii * n_elem + i_elem;
                    a_code[idx] = a_sum[idx] / inv;
                }
            }
        }

        if i_iter > 0 && f_total >= (f_prev_total * VEC1_PQ_KMEANS_STOPVAL) {
            break;
        }
        f_prev_total = f_total;
    }

    if let Some((agg, _)) = logger {
        agg.end_timer(VEC1_TRAINING_COARSE_KMEANS);
        agg.n_completed_work += VEC1_TRAINING_WORK_COARSE2;
    }
    Ok(())
}

// ============================================================================
// PQ Codebook Training (`vec1.c:3567-3670`)
// ============================================================================

fn train_one_codebook(
    p_train: &TrainVectors,
    n_code_elem: usize,
    i_off: usize,
    a_code: &mut [f32],
) -> Result<()> {
    let mut sub_vecs = TrainVectors::alloc_full(n_code_elem, p_train.n_vec)?;
    let n_copy = n_code_elem.min(p_train.n_elem - i_off);
    for ii in 0..p_train.n_vec {
        let src = p_train.get(ii);
        let dst = sub_vecs.get_mut(ii);
        dst[..n_copy].copy_from_slice(&src[i_off..i_off + n_copy]);
    }
    ann1_kmeans(None, &sub_vecs, 1, VEC1_PQ_CODEBOOK_SZ, a_code)
}

fn train_pq_codebooks(
    p_train: &TrainVectors,
    n_codesize: usize,
    n_code_elem: usize,
    n_thread: usize,
    a_book: &mut [f32],
) -> Result<()> {
    let book_stride = n_code_elem * VEC1_PQ_CODEBOOK_SZ;
    if n_thread <= 1 || n_codesize <= 1 {
        for ii in 0..n_codesize {
            let dst = &mut a_book[ii * book_stride..(ii + 1) * book_stride];
            train_one_codebook(p_train, n_code_elem, ii * n_code_elem, dst)?;
        }
        return Ok(());
    }
    let next_idx = std::sync::atomic::AtomicUsize::new(0);
    let err_slot: Mutex<Option<SqliteError>> = Mutex::new(None);
    let book_slices: Mutex<Vec<(usize, &mut [f32])>> = Mutex::new(
        a_book
            .chunks_mut(book_stride)
            .enumerate()
            .collect::<Vec<_>>(),
    );
    let n_workers = n_thread.min(n_codesize);
    let _ = next_idx;
    std::thread::scope(|s| {
        for _ in 0..n_workers {
            let book_slices = &book_slices;
            let err_slot = &err_slot;
            s.spawn(move || loop {
                if err_slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_some() {
                    break;
                }
                let job = {
                    let mut guard = book_slices
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.pop()
                };
                let Some((ii, dst)) = job else {
                    break;
                };
                if let Err(e) = train_one_codebook(p_train, n_code_elem, ii * n_code_elem, dst) {
                    let mut eg = err_slot
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if eg.is_none() {
                        *eg = Some(e);
                    }
                    break;
                }
            });
        }
    });
    if let Some(e) = err_slot.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner) {
        return Err(e);
    }
    Ok(())
}

// ============================================================================
// Jacobi SVD, Covariance Matrix & OPQ Rotation (`vec1.c:3672-4932`)
// ============================================================================

fn transpose_matrix(a: &mut [f64], d: usize) {
    for i in 0..d.saturating_sub(1) {
        for j in (i + 1)..d {
            a.swap(i * d + j, j * d + i);
        }
    }
}

/// `vec1JacobiDoOnePair` (`vec1.c:3682` Jacobi SVD pair rotation).
#[optimize(speed)]
fn jacobi_do_one_pair(p: usize, q: usize, a: &mut [f64], d: usize, vt: &mut [f64], f_tol: f64) -> i32 {
    debug_assert!(p < q);
    let p_off = p * d;
    let q_off = q * d;
    let (a_lo, a_hi) = a.split_at_mut(q_off);
    let ap_row = &mut a_lo[p_off..p_off + d];
    let aq_row = &mut a_hi[..d];

    let mut alpha = 0.0f64;
    let mut beta = 0.0f64;
    let mut gamma = 0.0f64;
    for (&ap, &aq) in ap_row.iter().zip(aq_row.iter()) {
        alpha += ap * ap;
        beta += aq * aq;
        gamma += ap * aq;
    }

    if gamma != 0.0 && gamma.abs() >= f_tol * (alpha * beta).sqrt() {
        let zeta = (beta - alpha) / (2.0 * gamma);
        let t = if zeta >= 0.0 {
            1.0 / (zeta + (1.0 + zeta * zeta).sqrt())
        } else {
            -1.0 / (-zeta + (1.0 + zeta * zeta).sqrt())
        };
        let c = 1.0 / (1.0 + t * t).sqrt();
        let s = -c * t;

        for (ap, aq) in ap_row.iter_mut().zip(aq_row.iter_mut()) {
            let wp = *ap;
            let wq = *aq;
            *ap = c * wp + s * wq;
            *aq = -s * wp + c * wq;
        }
        let (vt_lo, vt_hi) = vt.split_at_mut(q_off);
        let vtp_row = &mut vt_lo[p_off..p_off + d];
        let vtq_row = &mut vt_hi[..d];
        for (vp, vq) in vtp_row.iter_mut().zip(vtq_row.iter_mut()) {
            let old_p = *vp;
            let old_q = *vq;
            *vp = c * old_p + s * old_q;
            *vq = -s * old_p + c * old_q;
        }
        return 1;
    }
    0
}

fn round_robin_pair(n: usize, r: usize, k: usize) -> (usize, usize) {
    if k == 0 {
        (0, n - 1 - r)
    } else {
        let a = ((n - 1) + k - 1 - r) % (n - 1);
        let b = ((n - 2) + (n - k - 1) - r) % (n - 1);
        (a + 1, b + 1)
    }
}

/// `vec1JacobiSVD` (`vec1.c:4019`).
#[allow(clippy::too_many_arguments)]
fn jacobi_svd(
    a: &mut [f64],
    d: usize,
    u: &mut [f64],
    s: &mut [f64],
    vt: &mut [f64],
    n_max_iter: usize,
    f_tol: f64,
    n_thread: usize,
) -> Result<()> {
    let n_job = n_thread + usize::from(n_thread == 1);
    let n_blk = n_job * 2;
    let n_step = n_blk - 1;
    let n_col_per_blk = d.div_ceil(n_blk);
    let _g = charge_bytes(n_job * 64)?;

    vt.fill(0.0);
    for j in 0..d {
        vt[j * d + j] = 1.0;
    }

    for _sweep in 0..n_max_iter {
        let mut total_apply = 0i32;
        for i_step in 0..n_step {
            for i_job in 0..n_job {
                let (mut b1, mut b2) = round_robin_pair(n_blk, i_step, i_job);
                if b1 > b2 {
                    std::mem::swap(&mut b1, &mut b2);
                }
                let p0 = b1 * n_col_per_blk;
                let q0 = b2 * n_col_per_blk;
                let p1 = (p0 + n_col_per_blk).min(d);
                let q1 = (q0 + n_col_per_blk).min(d);

                for p in p0..p1 {
                    for q in q0..q1 {
                        total_apply += jacobi_do_one_pair(p, q, a, d, vt, f_tol);
                    }
                }
                if i_step == 0 {
                    for p in p0..p1 {
                        for q in (p + 1)..p1 {
                            total_apply += jacobi_do_one_pair(p, q, a, d, vt, f_tol);
                        }
                    }
                    for p in q0..q1 {
                        for q in (p + 1)..q1 {
                            total_apply += jacobi_do_one_pair(p, q, a, d, vt, f_tol);
                        }
                    }
                }
            }
        }
        if total_apply == 0 {
            break;
        }
    }

    transpose_matrix(vt, d);

    for j in 0..d {
        let mut norm = 0.0f64;
        for r in 0..d {
            let v = a[j * d + r];
            norm += v * v;
        }
        norm = norm.sqrt();
        s[j] = norm;
        if norm > f_tol {
            for r in 0..d {
                u[j * d + r] = a[j * d + r] / norm;
            }
        } else {
            for r in 0..d {
                u[j * d + r] = if r == j { 1.0 } else { 0.0 };
            }
        }
    }
    Ok(())
}

/// Column-major matrix multiply `a_out = a1 * a2` (`vec1MatrixMultiply`, `vec1.c:4105`).
fn matrix_multiply_d(a_out: &mut [f32], a1: &[f64], a2: &[f64], d: usize) {
    a_out.fill(0.0);
    for j in 0..d {
        for k in 0..d {
            let a2_kj = a2[k + j * d];
            for i in 0..d {
                a_out[i + j * d] += (a1[i + k * d] * a2_kj) as f32;
            }
        }
    }
}

/// Column-major float matrix multiply (`vec1MatrixMultiplyF`, `vec1.c:4135`).
fn matrix_multiply_f(a_out: &mut [f32], a1: &[f32], a2: &[f32], d: usize) {
    a_out.fill(0.0);
    for j in 0..d {
        for k in 0..d {
            let a2_kj = a2[k + j * d];
            for i in 0..d {
                a_out[i + j * d] += a1[i + k * d] * a2_kj;
            }
        }
    }
}

fn test_orthogonality(m: &[f64], d: usize) -> f64 {
    let mut err = 0.0f64;
    for i in 0..d {
        for j in 0..d {
            let mut dot = 0.0f64;
            for r in 0..d {
                dot += m[i * d + r] * m[j * d + r];
            }
            let diff = dot - if i == j { 1.0 } else { 0.0 };
            err += diff * diff;
        }
    }
    err.sqrt()
}

fn test_reconstruction(a: &[f64], u: &[f64], s: &[f64], vt: &[f64], d: usize) -> f64 {
    let mut err = 0.0f64;
    let mut nrm = 0.0f64;
    for row in 0..d {
        for col in 0..d {
            let mut val = 0.0f64;
            for k in 0..d {
                val += u[k * d + row] * s[k] * vt[col * d + k];
            }
            let av = a[col * d + row];
            let diff = av - val;
            err += diff * diff;
            nrm += av * av;
        }
    }
    (err / nrm).sqrt()
}

fn svd_self_test(a: &[f64], u: &[f64], s: &[f64], vt: &[f64], d: usize) -> Result<()> {
    const THRESHOLD: f64 = 0.00001;
    let f_orth_u = test_orthogonality(u, d);
    let f_orth_vt = test_orthogonality(vt, d);
    let f_recon = test_reconstruction(a, u, s, vt, d);
    if f_orth_u > THRESHOLD || f_orth_vt > THRESHOLD || f_recon > THRESHOLD {
        return Err(SqliteError::new(
            ErrorCode::Error,
            format!("vec1: SVD error - fOrthU={f_orth_u:.6}, fOrthVT={f_orth_vt:.6}, fReconstruction={f_recon:.6}"),
        ));
    }
    Ok(())
}

/// `vec1CovarianceWork` (`vec1.c:4476`) for subspace `i_sub`.
#[optimize(speed)]
fn covariance_subspace(
    a_m_rows: &mut [f64],
    a_code: &[f32],
    p_vec: &TrainVectors,
    n_code_elem: usize,
    i_sub_off: usize,
    n_kk: usize,
) {
    let n_vec = p_vec.n_vec;
    let n_elem = p_vec.n_elem;
    let need_pad = n_kk < n_code_elem;
    let mut pad_buf = if need_pad {
        vec![0.0f32; VEC1_COVAR_NVEC * n_code_elem]
    } else {
        Vec::new()
    };

    let mut ii = 0usize;
    while ii + VEC1_COVAR_NVEC <= n_vec {
        let a_vec: [&[f32]; VEC1_COVAR_NVEC] = [
            p_vec.get(ii),
            p_vec.get(ii + 1),
            p_vec.get(ii + 2),
            p_vec.get(ii + 3),
        ];
        let mut a_best = [0usize; VEC1_COVAR_NVEC];
        if need_pad {
            for vv in 0..VEC1_COVAR_NVEC {
                let dst = &mut pad_buf[vv * n_code_elem..(vv + 1) * n_code_elem];
                dst[..n_kk].copy_from_slice(&a_vec[vv][i_sub_off..i_sub_off + n_kk]);
                dst[n_kk..].fill(0.0);
            }
            let a_sub: [&[f32]; VEC1_COVAR_NVEC] = [
                &pad_buf[0..n_code_elem],
                &pad_buf[n_code_elem..2 * n_code_elem],
                &pad_buf[2 * n_code_elem..3 * n_code_elem],
                &pad_buf[3 * n_code_elem..4 * n_code_elem],
            ];
            best_match_n(n_code_elem, a_code, VEC1_PQ_CODEBOOK_SZ, &a_sub, &mut a_best, None);
        } else {
            let a_sub: [&[f32]; VEC1_COVAR_NVEC] = [
                &a_vec[0][i_sub_off..i_sub_off + n_code_elem],
                &a_vec[1][i_sub_off..i_sub_off + n_code_elem],
                &a_vec[2][i_sub_off..i_sub_off + n_code_elem],
                &a_vec[3][i_sub_off..i_sub_off + n_code_elem],
            ];
            best_match_n(n_code_elem, a_code, VEC1_PQ_CODEBOOK_SZ, &a_sub, &mut a_best, None);
        }

        let v0 = &a_vec[0][..n_elem];
        let v1 = &a_vec[1][..n_elem];
        let v2 = &a_vec[2][..n_elem];
        let v3 = &a_vec[3][..n_elem];
        for kk in 0..n_kk {
            let s0 = f64::from(a_code[a_best[0] * n_code_elem + kk]);
            let s1 = f64::from(a_code[a_best[1] * n_code_elem + kk]);
            let s2 = f64::from(a_code[a_best[2] * n_code_elem + kk]);
            let s3 = f64::from(a_code[a_best[3] * n_code_elem + kk]);
            let row = &mut a_m_rows[kk * n_elem..(kk + 1) * n_elem];
            for d in 0..n_elem {
                let mut acc = row[d];
                acc += s0 * f64::from(v0[d]);
                acc += s1 * f64::from(v1[d]);
                acc += s2 * f64::from(v2[d]);
                acc += s3 * f64::from(v3[d]);
                row[d] = acc;
            }
        }
        ii += VEC1_COVAR_NVEC;
    }

    while ii < n_vec {
        let a_vec = p_vec.get(ii);
        let i_best = if need_pad {
            pad_buf[..n_kk].copy_from_slice(&a_vec[i_sub_off..i_sub_off + n_kk]);
            pad_buf[n_kk..n_code_elem].fill(0.0);
            best_match_simple(a_code, VEC1_PQ_CODEBOOK_SZ, &pad_buf[..n_code_elem], n_code_elem, None)
        } else {
            best_match_simple(
                a_code,
                VEC1_PQ_CODEBOOK_SZ,
                &a_vec[i_sub_off..i_sub_off + n_code_elem],
                n_code_elem,
                None,
            )
        };
        let a_sub_hat = &a_code[i_best * n_code_elem..(i_best + 1) * n_code_elem];
        let v = &a_vec[..n_elem];
        for kk in 0..n_kk {
            let s = f64::from(a_sub_hat[kk]);
            let row = &mut a_m_rows[kk * n_elem..(kk + 1) * n_elem];
            for (dst, &val) in row.iter_mut().zip(v.iter()) {
                *dst += s * f64::from(val);
            }
        }
        ii += 1;
    }
}

/// `vec1RotateVectorN` (`vec1.c:4734` scalar path).
fn rotate_all_vectors(
    p_in: &TrainVectors,
    p_out: &mut TrainVectors,
    a_rotation: &[f32],
) {
    let n_elem = p_in.n_elem;
    for ii in 0..p_in.n_vec {
        let v_in = p_in.get(ii);
        let v_out = p_out.get_mut(ii);
        rotate_vector(n_elem, a_rotation, v_in, v_out);
    }
}

// ============================================================================
// `Vec1TrainAgg` Aggregate Implementation (`vec1.c:3367-5315`)
// ============================================================================

pub struct Vec1TrainAgg {
    list: Arc<Mutex<Vec1TabList>>,
    tv: Option<TrainVectors>,
    e_distance: u32,
    e_quant: i32,
    n_codesize: i32,
    n_bucket: i32,
    b_opq: i32,
    b_residual: bool,
    b_svd_verify: bool,
    b_wht: i32,
    n_thread: i32,
    n_opq_round: i32,
    z_log_function: Option<String>,
    z_profile_function: Option<String>,
    n_total_work: i32,
    n_completed_work: i32,
    n_code_elem: usize,
    b_hw_timer: bool,
    a_time: [u64; VEC1_TRAINING_NTIMER],
    step_failed: bool,
}

impl Vec1TrainAgg {
    pub fn new(list: Arc<Mutex<Vec1TabList>>) -> Self {
        Self {
            list,
            tv: None,
            e_distance: VEC1_TRAINING_DEFAULT_DISTANCE,
            e_quant: -1,
            n_codesize: -1,
            n_bucket: VEC1_TRAINING_DEFAULT_NBUCKET,
            b_opq: -1,
            b_residual: VEC1_TRAINING_DEFAULT_RESIDUAL,
            b_svd_verify: VEC1_TRAINING_DEFAULT_SVD_VERIFY,
            b_wht: -1,
            n_thread: 1,
            n_opq_round: VEC1_TRAINING_DEFAULT_NOPQ_ROUND,
            z_log_function: None,
            z_profile_function: None,
            n_total_work: 1,
            n_completed_work: 0,
            n_code_elem: 0,
            b_hw_timer: false,
            a_time: [0u64; VEC1_TRAINING_NTIMER],
            step_failed: false,
        }
    }

    fn start_timer(&mut self, i: usize) {
        if self.b_hw_timer {
            self.a_time[i] = self.a_time[i].wrapping_sub(hardware_timer());
        }
    }

    fn end_timer(&mut self, i: usize) {
        if self.b_hw_timer {
            self.a_time[i] = self.a_time[i].wrapping_add(hardware_timer());
        }
    }

    fn apply_train_cfg(&mut self, entry: &JsonCfgEntry<'_>) -> Result<()> {
        const OPTS: &[&str] = &[
            "distance",   // 0
            "codesize",   // 1
            "nbucket",    // 2
            "quantizer",  // 3
            "nthread",    // 4
            "svd_verify", // 5
            "opq",        // 6
            "progress",   // 7
            "residual",   // 8
            "wht",        // 9
            "nopq_round", // 10
            "profile",    // 11
            "index",      // 12
        ];
        let e_opt = config_enum(entry.key, OPTS, "option")?;
        match e_opt {
            0 => self.e_distance = config_distance(&entry.z_val)?,
            1 => {
                self.n_codesize = config_int(
                    entry.e_type,
                    entry.i_val,
                    VEC1_MIN_CODESIZE,
                    VEC1_MAX_CODESIZE,
                    true,
                    entry.key,
                )?;
            }
            2 => {
                self.n_bucket = config_int(
                    entry.e_type,
                    entry.i_val,
                    VEC1_MIN_BUCKET,
                    VEC1_MAX_BUCKET,
                    true,
                    entry.key,
                )?;
            }
            3 => self.e_quant = config_quantizer(&entry.z_val)?,
            4 => {
                self.n_thread = config_int(
                    entry.e_type,
                    entry.i_val,
                    1,
                    VEC1_MAX_NTHREAD,
                    false,
                    entry.key,
                )?;
            }
            5 => self.b_svd_verify = config_bool(entry.e_type, entry.i_val, entry.key)?,
            6 => self.b_opq = i32::from(config_bool(entry.e_type, entry.i_val, entry.key)?),
            7 => {
                let _g = charge_bytes(entry.z_val.len() + 1)?;
                self.z_log_function = Some(entry.z_val.clone());
            }
            8 => self.b_residual = config_bool(entry.e_type, entry.i_val, entry.key)?,
            9 => self.b_wht = i32::from(config_bool(entry.e_type, entry.i_val, entry.key)?),
            10 => {
                self.n_opq_round = config_int(
                    entry.e_type,
                    entry.i_val,
                    VEC1_MIN_NOPQ_ROUND,
                    VEC1_MAX_NOPQ_ROUND,
                    false,
                    entry.key,
                )?;
            }
            11 => {
                let _g = charge_bytes(entry.z_val.len() + 1)?;
                self.z_profile_function = Some(entry.z_val.clone());
            }
            _ => {
                if !entry.z_val.eq_ignore_ascii_case("trained") {
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        format!("unrecognized index '{}', should be 'trained'", entry.z_val),
                    ));
                }
            }
        }
        Ok(())
    }

    fn log(&self, sql: &mut Option<&mut dyn ScopedScalarSql>, msg: &str) -> Result<()> {
        let Some(ref func_name) = self.z_log_function else {
            return Ok(());
        };
        let Some(sql) = sql.as_deref_mut() else {
            return Ok(());
        };
        let percent = (100 * self.n_completed_work) / self.n_total_work.max(1);
        let escaped = func_name.replace('"', "\"\"");
        let q = format!("SELECT \"{escaped}\"(?, ?)");
        let mut stmt = sql.prepare_stmt(&q, crate::PrepareMode::V2, 0)?;
        let _guard = crate::LentBindGuard::enter();
        stmt.bind(1, i64::from(percent))?;
        stmt.bind_text(2, msg)?;
        drop(_guard);
        let step_res = sql.step_stmt(&mut stmt);
        let fin_res = sql.finalize_stmt(stmt);
        match step_res {
            Ok(StepResult::Row(_) | StepResult::Done) => fin_res,
            Err(e) => {
                let _ = fin_res;
                Err(e)
            }
        }
    }

    fn log_times(&self, sql: &mut Option<&mut dyn ScopedScalarSql>) -> Result<()> {
        let Some(ref prof_name) = self.z_profile_function else {
            return Ok(());
        };
        let Some(sql) = sql.as_deref_mut() else {
            return Ok(());
        };
        let f_total = self.a_time[VEC1_TRAINING_TOTAL] as f64;
        let counters: [(&str, usize); 8] = [
            ("rot_codebooks", VEC1_TRAINING_ROT_CODEBOOKS),
            ("rot_covariance", VEC1_TRAINING_ROT_COVARIANCE),
            ("rot_jacobi", VEC1_TRAINING_ROT_JACOBI),
            ("rot_vectors", VEC1_TRAINING_ROT_VECTORS),
            ("coarse_init", VEC1_TRAINING_COARSE_INIT),
            ("coarse_lloyds", VEC1_TRAINING_COARSE_KMEANS),
            ("residuals", VEC1_TRAINING_RESIDUALS),
            ("codebooks", VEC1_TRAINING_CODEBOOKS),
        ];
        let escaped = prof_name.replace('"', "\"\"");
        for icall in 0..2 {
            let mut body = String::new();
            for (ii, &(name, idx)) in counters.iter().enumerate() {
                if ii > 0 {
                    body.push_str(", ");
                }
                if icall == 0 {
                    let pct = if f_total == 0.0 {
                        0.0
                    } else {
                        (self.a_time[idx] as f64) * 100.0 / f_total
                    };
                    body.push_str(&format!("\"{name}\": {pct:.2}"));
                } else {
                    let val = self.a_time[idx];
                    let fmt_v = if val > 1_000_000_000 {
                        format!("{:.2}G", val as f64 / 1_000_000_000.0)
                    } else if val > 10_000_000 {
                        format!("{}M", val / 1_000_000)
                    } else if val > 1_000_000 {
                        format!("{:.2}M", val as f64 / 1_000_000.0)
                    } else if val > 10_000 {
                        format!("{}K", val / 1_000)
                    } else if val > 1_000 {
                        format!("{:.2}K", val as f64 / 1_000.0)
                    } else {
                        format!("{val}")
                    };
                    body.push_str(&format!("\"{name}\": \"{fmt_v}\""));
                }
            }
            let q = format!("SELECT \"{escaped}\"('{{{body}}}')");
            let res = sql.run_one(&q)?;
            if let Some(err) = res.step_error {
                return Err(err);
            }
        }
        Ok(())
    }

    fn pq_find_rotation(
        &mut self,
        p_train: &TrainVectors,
        a_book: &[f32],
        a_rotation: &mut [f32],
    ) -> Result<()> {
        let n_elem = p_train.n_elem;
        let n_elem2 = n_elem * n_elem;
        let (mut a_m, _g_m) = alloc_tracked_vec::<f64>(n_elem2)?;
        let (mut a_vt, _g_vt) = alloc_tracked_vec::<f64>(n_elem2)?;
        let (mut a_u, _g_u) = alloc_tracked_vec::<f64>(n_elem2)?;
        let (mut a_w, _g_w) = alloc_tracked_vec::<f64>(n_elem2)?;
        let (mut a_s, _g_s) = alloc_tracked_vec::<f64>(n_elem)?;

        self.start_timer(VEC1_TRAINING_ROT_COVARIANCE);
        let n_codesize = self.n_codesize as usize;
        let n_code_elem = self.n_code_elem;
        let book_stride = n_code_elem * VEC1_PQ_CODEBOOK_SZ;
        let n_thread = (self.n_thread as usize).max(1);

        if n_thread <= 1 || n_codesize <= 1 {
            for i_sub in 0..n_codesize {
                let i_sub_off = i_sub * n_code_elem;
                let n_kk = n_code_elem.min(n_elem - i_sub_off);
                let a_code = &a_book[i_sub * book_stride..(i_sub + 1) * book_stride];
                let rows = &mut a_m[i_sub_off * n_elem..(i_sub_off + n_kk) * n_elem];
                covariance_subspace(rows, a_code, p_train, n_code_elem, i_sub_off, n_kk);
            }
        } else {
            let mut sub_slices: Vec<(usize, usize, usize, &mut [f64])> = Vec::with_capacity(n_codesize);
            let mut rest = a_m.as_mut_slice();
            for i_sub in 0..n_codesize {
                let i_sub_off = i_sub * n_code_elem;
                let n_kk = n_code_elem.min(n_elem - i_sub_off);
                let (part, next) = rest.split_at_mut(n_kk * n_elem);
                rest = next;
                sub_slices.push((i_sub, i_sub_off, n_kk, part));
            }
            let work = Mutex::new(sub_slices);
            let n_workers = n_thread.min(n_codesize);
            std::thread::scope(|s| {
                for _ in 0..n_workers {
                    let work = &work;
                    s.spawn(move || loop {
                        let item = {
                            work.lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .pop()
                        };
                        let Some((i_sub, i_sub_off, n_kk, rows)) = item else {
                            break;
                        };
                        let a_code = &a_book[i_sub * book_stride..(i_sub + 1) * book_stride];
                        covariance_subspace(rows, a_code, p_train, n_code_elem, i_sub_off, n_kk);
                    });
                }
            });
        }
        self.end_timer(VEC1_TRAINING_ROT_COVARIANCE);

        self.start_timer(VEC1_TRAINING_ROT_JACOBI);
        a_w.copy_from_slice(&a_m);
        jacobi_svd(&mut a_w, n_elem, &mut a_u, &mut a_s, &mut a_vt, 50, 1e-14, n_thread)?;
        self.end_timer(VEC1_TRAINING_ROT_JACOBI);

        matrix_multiply_d(a_rotation, &a_u, &a_vt, n_elem);
        if self.b_svd_verify {
            svd_self_test(&a_m, &a_u, &a_s, &a_vt, n_elem)?;
        }
        Ok(())
    }

    fn train_rotation(
        &mut self,
        sql: &mut Option<&mut dyn ScopedScalarSql>,
        a_book: &mut [f32],
        a_rotation: &mut [f32],
    ) -> Result<()> {
        let tv = self.tv.as_ref().expect("tv present");
        let n_elem = tv.n_elem;
        let n_mat = n_elem * n_elem;
        let (mut a_rot, _g1) = alloc_tracked_vec::<f32>(n_mat)?;
        let (mut a_rot2, _g2) = alloc_tracked_vec::<f32>(n_mat)?;
        let mut p_train = tv.deep_copy()?;

        for i_round in 0..(self.n_opq_round as usize) {
            let msg = format!("OPQ round {}/{}", i_round + 1, self.n_opq_round);
            self.log(sql, &msg)?;

            self.start_timer(VEC1_TRAINING_ROT_CODEBOOKS);
            train_pq_codebooks(
                &p_train,
                self.n_codesize as usize,
                self.n_code_elem,
                self.n_thread as usize,
                a_book,
            )?;
            self.end_timer(VEC1_TRAINING_ROT_CODEBOOKS);

            self.pq_find_rotation(&p_train, a_book, &mut a_rot)?;

            if i_round == 0 {
                a_rotation.copy_from_slice(&a_rot);
            } else {
                a_rot2.copy_from_slice(a_rotation);
                matrix_multiply_f(a_rotation, &a_rot2, &a_rot, n_elem);
            }

            self.start_timer(VEC1_TRAINING_ROT_VECTORS);
            if let Some(ref orig_tv) = self.tv {
                rotate_all_vectors(orig_tv, &mut p_train, a_rotation);
            }
            self.end_timer(VEC1_TRAINING_ROT_VECTORS);
            self.n_completed_work += VEC1_TRAINING_WORK_OPQ;
        }

        // Replace tv with the rotated vectors (`vec1.c:4925`)
        self.tv = Some(p_train);
        Ok(())
    }

    fn find_residuals(&mut self, a_centroid: &[f32]) -> Result<()> {
        let Some(ref mut tv) = self.tv else {
            return Ok(());
        };
        let n_elem = tv.n_elem;
        let n_bucket = self.n_bucket as usize;
        for ii in 0..tv.n_vec {
            let v = tv.get_mut(ii);
            let ib = best_match_simple(a_centroid, n_bucket, v, n_elem, None);
            sub_in_place(v, &a_centroid[ib * n_elem..(ib + 1) * n_elem], n_elem);
        }
        Ok(())
    }
}

impl WindowAggregateInstance for Vec1TrainAgg {
    fn needs_scoped_sql(&self) -> bool {
        true
    }

    fn step(&mut self, _args: &[RuntimeValue]) -> Result<()> {
        Err(SqliteError::misuse("vec1_train requires scoped SQL context"))
    }

    /// `vec1TrainStep` (`vec1.c:3367`).
    fn step_scoped(
        &mut self,
        args: &[RuntimeValue],
        sql: Option<&mut dyn ScopedScalarSql>,
    ) -> Result<()> {
        if self.step_failed {
            return Ok(());
        }
        let blob_bytes: Vec<u8> = match &args[0].value {
            Value::Null => Vec::new(),
            Value::Blob(b) => b.clone(),
            Value::Text(s) => s.as_bytes().to_vec(),
            Value::RawText(b) => b.clone(),
            other => other.to_text_lossy().into_bytes(),
        };
        let n = blob_bytes.len();
        if let Err(msg) = check_vector_size(n) {
            self.step_failed = true;
            return Err(SqliteError::new(ErrorCode::Error, format!("vec1_train: {msg}")));
        }
        if bytes_is_non_finite(&blob_bytes) {
            self.step_failed = true;
            return Err(SqliteError::new(
                ErrorCode::Error,
                "vec1_train: non-finite value not allowed in vector",
            ));
        }
        let n_elem = n / 4;
        if let Some(ref tv) = self.tv {
            if tv.n_elem != n_elem {
                self.step_failed = true;
                return Err(SqliteError::new(ErrorCode::Error, "vec1_train: bad argument"));
            }
        } else {
            // First row: initialize training parameters
            {
                let st = self
                    .list
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                self.n_thread = st.n_thread;
                self.b_hw_timer = st.b_hw_timer;
            }
            self.e_distance = VEC1_TRAINING_DEFAULT_DISTANCE;
            self.n_bucket = VEC1_TRAINING_DEFAULT_NBUCKET;
            self.n_opq_round = VEC1_TRAINING_DEFAULT_NOPQ_ROUND;
            self.b_svd_verify = VEC1_TRAINING_DEFAULT_SVD_VERIFY;
            self.b_residual = VEC1_TRAINING_DEFAULT_RESIDUAL;
            self.e_quant = -1;
            self.n_codesize = -1;
            self.b_wht = -1;
            self.b_opq = -1;

            if args.len() == 2 {
                let z_cfg = args[1].value.to_text_lossy();
                let Some(sql) = sql else {
                    self.step_failed = true;
                    return Err(SqliteError::misuse("vec1_train requires SQL context"));
                };
                if let Err(e) = parse_json_config_scoped(sql, &z_cfg, |entry| self.apply_train_cfg(entry)) {
                    self.step_failed = true;
                    return Err(e);
                }
            }

            if self.e_quant < 0 {
                if self.n_codesize <= 0 {
                    self.e_quant = VEC1_QUANTIZE_NONE;
                } else if self.b_opq > 0 {
                    self.e_quant = VEC1_QUANTIZE_OPQ;
                } else {
                    self.e_quant = VEC1_QUANTIZE_PQ;
                }
            }
            if self.b_wht < 0 {
                self.b_wht = i32::from(self.e_quant == VEC1_QUANTIZE_BQ);
            }
            if self.b_wht != 0 && self.e_quant == VEC1_QUANTIZE_OPQ {
                self.step_failed = true;
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "vec1: wht may not be used with opq quantizer",
                ));
            }
            if self.e_quant == VEC1_QUANTIZE_NONE {
                self.n_codesize = 0;
                self.b_residual = false;
            } else if self.e_quant == VEC1_QUANTIZE_BQ {
                let one_bit = (n_elem as i32 + 7) / 8;
                if self.n_codesize <= 0 || self.n_codesize >= one_bit {
                    self.n_codesize = one_bit;
                } else {
                    self.n_codesize = (n_elem as i32 + 15) / 16;
                }
            } else if self.n_codesize <= 0 {
                if self.e_quant == VEC1_QUANTIZE_PQ {
                    self.n_codesize = (n_elem as i32 + 7) / 8;
                } else {
                    self.n_codesize = 32;
                }
            }

            if self.e_quant == VEC1_QUANTIZE_PQ || self.e_quant == VEC1_QUANTIZE_OPQ {
                let cs = self.n_codesize as usize;
                self.n_code_elem = n_elem.div_ceil(cs);
                self.n_codesize = n_elem.div_ceil(self.n_code_elem) as i32;
            }
            self.tv = Some(TrainVectors::new(n_elem));
        }

        if let Some(ref mut tv) = self.tv
            && let Err(e) = tv.push_bytes(&blob_bytes)
        {
            self.step_failed = true;
            return Err(e);
        }
        Ok(())
    }

    fn finalize(&mut self) -> Result<RuntimeValue> {
        self.finalize_scoped(None)
    }

    /// `vec1TrainFinal` (`vec1.c:5155`).
    fn finalize_scoped(
        &mut self,
        mut sql: Option<&mut dyn ScopedScalarSql>,
    ) -> Result<RuntimeValue> {
        if self.step_failed {
            return Ok(RuntimeValue::plain(Value::Null));
        }
        let n_vec = self.tv.as_ref().map_or(0, |t| t.n_vec);
        if n_vec == 0 {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "too few training vectors (have 0, require more than that)",
            ));
        }
        let b_pq = self.e_quant == VEC1_QUANTIZE_PQ || self.e_quant == VEC1_QUANTIZE_OPQ;
        if self.n_bucket > 0 || b_pq {
            let mut n_req = (self.n_bucket as usize) * 4;
            if b_pq {
                n_req = n_req.max(VEC1_PQ_TRAINING_SET_MIN);
            }
            if n_vec < n_req {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("too few training vectors (require {n_req}, have {n_vec})"),
                ));
            }
        }

        // Work init (`vec1TrainWorkInit`, `vec1.c:5083`)
        let mut n_total = 0i32;
        if self.e_quant == VEC1_QUANTIZE_OPQ {
            n_total += VEC1_TRAINING_WORK_OPQ * self.n_opq_round;
        }
        if self.n_bucket > 0 {
            n_total += VEC1_TRAINING_WORK_COARSE1 + VEC1_TRAINING_WORK_COARSE2;
        }
        if b_pq {
            n_total += VEC1_TRAINING_WORK_CODEBOOKS;
        }
        self.n_total_work = n_total.max(1);

        // Validate & invoke initial progress callback (`vec1TrainPrepareLog` + `vec1TrainLog`)
        self.log(&mut sql, "vectors loaded, starting training")?;

        self.start_timer(VEC1_TRAINING_TOTAL);

        // Normalize for cosine distance
        if self.e_distance == VEC1_DISTANCE_COS
            && let Some(ref mut tv) = self.tv
        {
            for ii in 0..tv.n_vec {
                normalize_vector(tv.get_mut(ii));
            }
        }

        let n_elem = self.tv.as_ref().expect("tv").n_elem;
        let n_bucket = self.n_bucket as usize;
        let n_codesize = self.n_codesize as usize;
        let n_book_floats = if b_pq {
            n_codesize * self.n_code_elem * VEC1_PQ_CODEBOOK_SZ
        } else {
            0
        };
        let n_cent_floats = n_bucket * n_elem;
        let n_rot_floats = if self.e_quant == VEC1_QUANTIZE_OPQ {
            n_elem * n_elem
        } else {
            0
        };

        let n_byte = VEC1_HEADER_SIZE + (n_book_floats + n_cent_floats + n_rot_floats) * 4;
        let (mut a_byte, _g_out) = alloc_tracked_vec::<u8>(n_byte)?;

        let mut a_book = if n_book_floats > 0 {
            vec![0.0f32; n_book_floats]
        } else {
            Vec::new()
        };
        let mut a_centroid = if n_cent_floats > 0 {
            vec![0.0f32; n_cent_floats]
        } else {
            Vec::new()
        };
        let mut a_rotation = if n_rot_floats > 0 {
            vec![0.0f32; n_rot_floats]
        } else {
            Vec::new()
        };

        let flags = VEC1_MODEL_INDEX
            | if self.n_bucket > 0 && self.b_residual {
                VEC1_MODEL_RESIDUAL
            } else {
                0
            }
            | if self.e_quant == VEC1_QUANTIZE_OPQ {
                VEC1_MODEL_ROTATE
            } else {
                0
            }
            | if self.b_wht != 0 { VEC1_MODEL_WHT } else { 0 }
            | if self.e_quant == VEC1_QUANTIZE_BQ {
                VEC1_MODEL_BITQUANT
            } else {
                0
            };
        Vec1ModelHeader::write(
            &mut a_byte[..VEC1_HEADER_SIZE],
            flags,
            n_elem as u32,
            self.n_codesize as u32,
            self.n_bucket as u32,
            self.e_distance,
        );

        if self.e_quant == VEC1_QUANTIZE_OPQ {
            self.train_rotation(&mut sql, &mut a_book, &mut a_rotation)?;
        } else if self.b_wht != 0
            && let Some(ref mut tv) = self.tv
        {
            for ii in 0..tv.n_vec {
                apply_wht(tv.get_mut(ii));
            }
        }

        if n_bucket > 0 {
            // Temporarily take `tv` out so we can pass `&mut self` as logger into `ann1_kmeans`
            let tv_owned = self.tv.take().expect("tv");
            let n_thread = self.n_thread as usize;
            let res = ann1_kmeans(
                Some((self, &mut sql)),
                &tv_owned,
                n_thread,
                n_bucket,
                &mut a_centroid,
            );
            self.tv = Some(tv_owned);
            res?;

            if b_pq && self.b_residual {
                self.log(&mut sql, "calculating residuals")?;
                self.start_timer(VEC1_TRAINING_RESIDUALS);
                self.find_residuals(&a_centroid)?;
                self.end_timer(VEC1_TRAINING_RESIDUALS);
            }
        }

        if b_pq {
            self.log(&mut sql, "PQ codebook training")?;
            self.start_timer(VEC1_TRAINING_CODEBOOKS);
            let tv = self.tv.as_ref().expect("tv");
            train_pq_codebooks(
                tv,
                n_codesize,
                self.n_code_elem,
                self.n_thread as usize,
                &mut a_book,
            )?;
            self.n_completed_work += VEC1_TRAINING_WORK_CODEBOOKS;
            self.end_timer(VEC1_TRAINING_CODEBOOKS);
        }

        // Pack floats into `a_byte`
        let mut csr = VEC1_HEADER_SIZE;
        if !a_book.is_empty() {
            let sz = a_book.len() * 4;
            f32_slice_to_bytes(&a_book, &mut a_byte[csr..csr + sz]);
            csr += sz;
        }
        if !a_centroid.is_empty() {
            let sz = a_centroid.len() * 4;
            f32_slice_to_bytes(&a_centroid, &mut a_byte[csr..csr + sz]);
            csr += sz;
        }
        if !a_rotation.is_empty() {
            let sz = a_rotation.len() * 4;
            f32_slice_to_bytes(&a_rotation, &mut a_byte[csr..csr + sz]);
            csr += sz;
        }
        debug_assert_eq!(csr, n_byte);

        self.end_timer(VEC1_TRAINING_TOTAL);
        self.log(&mut sql, "training complete")?;
        self.log_times(&mut sql)?;

        Ok(RuntimeValue::plain(Value::Blob(a_byte)))
    }
}
