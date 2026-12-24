//! Fixed-order local vector kernels of the Lanczos process.
//!
//! Every reduction is split into chunks of [`VCHUNK`] elements; the partial sums of the chunks are added in chunk
//! order. With `par` (and the `rayon` feature) the chunks are computed on the caller's current rayon pool; the result
//! does not depend on the thread count or the schedule, nor on `par`. The element-wise kernels have no reduction and
//! give the same bits either way.
//!
//! Loop structure (bits unchanged by it): every accumulator takes its terms in element order within its chunk, but
//! several independent accumulators share one loop, so the loop is not bound by the latency of one serial chain of
//! adds. Multi-vector dots sweep a chunk of `w` once for [`JB`] vectors of `v` at a time (one accumulator each);
//! one-vector reductions sweep [`CB`] chunks side by side (one accumulator per chunk). The combinations
//! (`sub_comb`, `add_comb`) apply [`JB`] vectors per pass over a chunk, each element still taking the vectors in
//! order. The kernels before this rewrite are kept test-only in `reference.rs`, and the tests compare bits.

#![forbid(unsafe_code)]

use crate::scalar::Scalar;
use crate::{VCHUNK, c64};
#[cfg(feature = "rayon")]
use rayon::prelude::*;

#[cfg(all(test, feature = "rayon"))]
mod bench;
#[cfg(test)]
mod diff_tests;
pub(crate) mod lanes;
#[cfg(test)]
mod lanes_tests;
#[cfg(test)]
mod reference;

const ZERO: c64 = c64::new(0.0, 0.0);

/// Vectors of `v` taken per pass over a chunk by the multi-vector dots and combinations.
const JB: usize = 4;
/// Chunks swept side by side by a one-vector reduction.
const CB: usize = 4;

/// The fixed-lane-order variant of the reductions (see `lanes`); `None`: the default kernels of this file.
pub(crate) type Simd = Option<lanes::Sel>;

/// The selection of the solvers without a `simd` option: the `LAMELLAR_SOLVERS_SIMD` override when set, else the
/// default kernels.
#[inline]
fn simd() -> Simd {
    lanes::env_override().flatten()
}

/// Chunk `b` of `0..n`.
#[inline]
fn chunk_range(b: usize, n: usize) -> std::ops::Range<usize> {
    b * VCHUNK..((b + 1) * VCHUNK).min(n)
}

/// Whether to use the rayon pool.
#[inline]
fn use_par(par: bool) -> bool {
    cfg!(feature = "rayon") && par
}

/// The neutral element `f64` sums start from (`Iterator::sum`), so that accumulators written as loops give the bits
/// of the `.sum()` they replace, signed zeros included.
#[inline]
fn sum_zero() -> f64 {
    std::iter::empty::<f64>().sum()
}

/// `out[k] = sum_{i in w} conj(vs[k][lo + i]) w[i]` for the `B` vectors of `vs`, each accumulated from zero in element
/// order (one pass over `w`).
#[inline(always)]
fn dots_block_plain<S: Scalar, const B: usize>(vs: &[&[S]], w: &[S], lo: usize, out: &mut [S]) {
    let n = w.len();
    let vb: [&[S]; B] = std::array::from_fn(|k| &vs[k][lo..lo + n]);
    let wb: [&[S]; B] = std::array::from_fn(|_| w);
    let mut s = [S::zero(); B];
    dots_seg::<S, B>(&vb, &wb, n, &mut s);
    out[..B].copy_from_slice(&s);
}

/// Fewer than two blocks of vectors that do not fit in cache: swept one vector at a time, as the kernels before the
/// blocking did. With one block per chunk `w` streams from memory alongside the block, and at some sizes and
/// alignments (2^22 elements) that ran at 0.6-0.9x of the one-vector loops; with two blocks or more the chunk of `w`
/// is reused from cache and the blocks win.
#[inline(always)]
fn few_large<S>(k: usize, len: usize) -> bool {
    k < 2 * JB && len * std::mem::size_of::<S>() >= SKEW_MIN_BYTES
}

/// `out[j] = sum_{i in lo..hi} conj(v[j][i]) w[i]`, one vector at a time (the loop of the c64 kernels before the
/// blocking, as it was written: the shape of the loop matters at some alignments).
#[allow(clippy::needless_range_loop)]
fn dots_one_by_one<S: Scalar>(v: &[&[S]], w: &[S], lo: usize, hi: usize, out: &mut [S]) {
    for (j, vj) in v.iter().enumerate() {
        let mut s = S::zero();
        for i in lo..hi {
            s += vj[i].conj() * w[i];
        }
        out[j] = s;
    }
}

/// `out[j] = sum_{i in w} conj(v[j][lo + i]) w[i]` for every vector of `v`, [`JB`] vectors per pass.
fn dots_blocked<S: Scalar>(v: &[&[S]], w: &[S], lo: usize, out: &mut [S]) {
    let mut j = 0;
    while j + JB <= v.len() {
        dots_block::<S, JB>(&v[j..j + JB], w, lo, &mut out[j..j + JB]);
        j += JB;
    }
    let (r, o) = (&v[j..], &mut out[j..]);
    match r.len() {
        3 => dots_block::<S, 3>(r, w, lo, o),
        2 => dots_block::<S, 2>(r, w, lo, o),
        1 => dots_block::<S, 1>(r, w, lo, o),
        _ => {}
    }
}

/// `w[t] -= sum_k vs[k][lo + t] cs[k]` (`ADD` false) or `w[t] += ...` (`ADD` true) for the `B` vectors of `vs`, the
/// vectors in order for each element.
#[inline(always)]
fn comb_block_plain<S: Scalar, const B: usize, const ADD: bool>(
    vs: &[&[S]],
    cs: &[S],
    w: &mut [S],
    lo: usize,
) {
    let n = w.len();
    if B == 1 {
        // one vector: the loop shape of the kernels before the blocking (the blocked shape ran at 0.6x at 2^22
        // elements with congruent vectors)
        let (v0, c0) = (vs[0], cs[0]);
        for (t, x) in w.iter_mut().enumerate() {
            if ADD {
                *x += v0[lo + t] * c0;
            } else {
                *x -= v0[lo + t] * c0;
            }
        }
        return;
    }
    let vb: [&[S]; B] = std::array::from_fn(|k| &vs[k][lo..lo + n]);
    let cb: [S; B] = std::array::from_fn(|k| cs[k]);
    for (i, x) in w.iter_mut().enumerate() {
        let mut e = *x;
        for (vk, &ck) in vb.iter().zip(&cb) {
            if ADD {
                e += vk[i] * ck;
            } else {
                e -= vk[i] * ck;
            }
        }
        *x = e;
    }
}

/// Byte offset between the positions the vectors of a block are at (see [`dots_block`]). Vectors allocated alike sit
/// at addresses congruent modulo a large power of two, and sweeping several of them at the same index then runs at
/// a fraction of the speed of one (measured: 0.5x at 2^22 elements); shifting them against each other by this much
/// removes that.
const SKEW_BYTES: usize = 16 * 1024 + 64;
/// Vectors shorter than this (in bytes) are swept unskewed.
const SKEW_MIN_BYTES: usize = 8 << 20;

/// The skew in elements of `S` for vectors of `len` elements (0: none; vectors that fit in cache gain nothing from
/// it and pay for the ramps).
#[inline(always)]
fn skew<S>(len: usize) -> usize {
    if len * std::mem::size_of::<S>() < SKEW_MIN_BYTES {
        return 0;
    }
    SKEW_BYTES / std::mem::size_of::<S>()
}

/// The time segments of a skewed block of `b` vectors over `n` elements with skew `d`: vector `k` takes element
/// `t - k d` at time `t`. Calls `seg(t0, len, k0, k1)` for each nonempty segment `[t0, t0 + len)` in time order,
/// with vectors `k0..k1` active (`n >= (b - 1) d`).
#[inline(always)]
fn skew_segments(b: usize, n: usize, d: usize, mut seg: impl FnMut(usize, usize, usize, usize)) {
    let bound = |i: usize| if i < b { i * d } else { n + (i - b) * d };
    for s in 0..2 * b - 1 {
        let (t0, t1) = (bound(s), bound(s + 1));
        let k0 = if s >= b { s - b + 1 } else { 0 };
        let k1 = (s + 1).min(b);
        if t1 > t0 {
            seg(t0, t1 - t0, k0, k1);
        }
    }
}

/// `acc[k] += sum_{i < len} conj(v[k][i]) w[k][i]` for the `M` (vector, `w`) slice pairs, in element order.
#[inline(always)]
fn dots_seg<S: Scalar, const M: usize>(v: &[&[S]], w: &[&[S]], len: usize, acc: &mut [S]) {
    if len == 0 {
        return;
    }
    let vb: [&[S]; M] = std::array::from_fn(|k| &v[k][..len]);
    let wb: [&[S]; M] = std::array::from_fn(|k| &w[k][..len]);
    let mut s: [S; M] = std::array::from_fn(|k| acc[k]);
    // `w` is loaded one element ahead of `v`: when the vectors sit at congruent addresses (vectors allocated alike
    // do), loading both at the same index in the same cycle ran at 0.4x (one vector, 2^22 elements). The terms and
    // their order are unchanged.
    let mut wn: [S; M] = std::array::from_fn(|k| wb[k][0]);
    for i in 0..len - 1 {
        for k in 0..M {
            let wi = wn[k];
            wn[k] = wb[k][i + 1];
            s[k] += vb[k][i].conj() * wi;
        }
    }
    for k in 0..M {
        s[k] += vb[k][len - 1].conj() * wn[k];
    }
    acc[..M].copy_from_slice(&s);
}

/// `out[k] = sum_{i in w} conj(vs[k][lo + i]) w[i]` for the `B` vectors of `vs`, each accumulated from zero in element
/// order. The vectors are swept skewed by [`skew`] elements (vector `k` is `k` skews behind vector 0), which changes
/// when each term is added, not the order of any one sum.
#[inline(always)]
fn dots_block<S: Scalar, const B: usize>(vs: &[&[S]], w: &[S], lo: usize, out: &mut [S]) {
    let n = w.len();
    let d = skew::<S>(vs[0].len());
    if B == 1 || d == 0 || n < (B - 1) * d {
        return dots_block_plain::<S, B>(vs, w, lo, out);
    }
    let mut acc = [S::zero(); B];
    skew_segments(B, n, d, |t0, len, k0, k1| {
        let e = |k: usize| t0 - k * d;
        let v: [&[S]; B] = std::array::from_fn(|j| {
            let k = (k0 + j).min(k1 - 1);
            &vs[k][lo + e(k)..lo + e(k) + len]
        });
        let ws: [&[S]; B] = std::array::from_fn(|j| {
            let k = (k0 + j).min(k1 - 1);
            &w[e(k)..e(k) + len]
        });
        let a = &mut acc[k0..k1];
        match k1 - k0 {
            1 => dots_seg::<S, 1>(&v, &ws, len, a),
            2 => dots_seg::<S, 2>(&v, &ws, len, a),
            3 => dots_seg::<S, 3>(&v, &ws, len, a),
            4 => dots_seg::<S, 4>(&v, &ws, len, a),
            _ => unreachable!(),
        }
    });
    out[..B].copy_from_slice(&acc);
}

/// `w[e_k + i] -= v[k][i] c[k]` (`ADD`: `+=`) for `i < len` and the `M` vectors, the vectors in order at each `i`.
#[inline(always)]
fn comb_seg<S: Scalar, const M: usize, const ADD: bool>(
    v: &[&[S]],
    c: &[S],
    w: &mut [S],
    e: &[usize],
    len: usize,
) {
    let vb: [&[S]; M] = std::array::from_fn(|k| &v[k][..len]);
    let cb: [S; M] = std::array::from_fn(|k| c[k]);
    let eb: [usize; M] = std::array::from_fn(|k| e[k]);
    for i in 0..len {
        for k in 0..M {
            let x = &mut w[eb[k] + i];
            if ADD {
                *x += vb[k][i] * cb[k];
            } else {
                *x -= vb[k][i] * cb[k];
            }
        }
    }
}

/// `w[t] -= sum_k vs[k][lo + t] cs[k]` (`ADD` false) or `w[t] += ...` (`ADD` true) for the `B` vectors of `vs`, the
/// vectors in order for each element. Skewed like [`dots_block`]: vector `k` reaches an element `k` skews after
/// vector `k - 1`, so each element still takes the vectors in order.
#[inline(always)]
fn comb_block<S: Scalar, const B: usize, const ADD: bool>(
    vs: &[&[S]],
    cs: &[S],
    w: &mut [S],
    lo: usize,
) {
    let n = w.len();
    let d = skew::<S>(vs[0].len());
    if B == 1 || d == 0 || n < (B - 1) * d {
        return comb_block_plain::<S, B, ADD>(vs, cs, w, lo);
    }
    skew_segments(B, n, d, |t0, len, k0, k1| {
        let e = |k: usize| t0 - k * d;
        let pick = |j: usize| (k0 + j).min(k1 - 1);
        let v: [&[S]; B] =
            std::array::from_fn(|j| &vs[pick(j)][lo + e(pick(j))..lo + e(pick(j)) + len]);
        let c: [S; B] = std::array::from_fn(|j| cs[pick(j)]);
        let es: [usize; B] = std::array::from_fn(|j| e(pick(j)));
        match k1 - k0 {
            1 => comb_seg::<S, 1, ADD>(&v, &c, w, &es, len),
            2 => comb_seg::<S, 2, ADD>(&v, &c, w, &es, len),
            3 => comb_seg::<S, 3, ADD>(&v, &c, w, &es, len),
            4 => comb_seg::<S, 4, ADD>(&v, &c, w, &es, len),
            _ => unreachable!(),
        }
    });
}

/// `w -= sum_j c_j v_j` (`ADD` false) or `w += ...` (`ADD` true) on the chunk `w` at offset `lo`, [`JB`] vectors per
/// pass.
fn comb_blocked<S: Scalar, const ADD: bool>(v: &[&[S]], c: &[S], w: &mut [S], lo: usize) {
    let k = v.len().min(c.len());
    if k > 0 && few_large::<S>(k, v[0].len()) {
        for (vj, cj) in v[..k].chunks(1).zip(c[..k].chunks(1)) {
            comb_block::<S, 1, ADD>(vj, cj, w, lo);
        }
        return;
    }
    let mut j = 0;
    while j + JB <= k {
        comb_block::<S, JB, ADD>(&v[j..j + JB], &c[j..j + JB], w, lo);
        j += JB;
    }
    let (r, rc) = (&v[j..k], &c[j..k]);
    match r.len() {
        3 => comb_block::<S, 3, ADD>(r, rc, w, lo),
        2 => comb_block::<S, 2, ADD>(r, rc, w, lo),
        1 => comb_block::<S, 1, ADD>(r, rc, w, lo),
        _ => {}
    }
}

/// The per-chunk results of `acc += term(x_i, y_i)` over the [`VCHUNK`] chunks of `x` and `y` (equal lengths), in
/// chunk order: each chunk's accumulator starts at `zero` and takes its terms in element order, as a loop over that
/// chunk alone would. [`CB`] full chunks are swept side by side in one loop (independent chains), in parallel per
/// group of chunks with `par`.
fn chunk_partials<A, T>(
    x: &[A],
    y: &[A],
    zero: T,
    par: bool,
    term: impl Fn(A, A) -> T + Sync + Send,
) -> Vec<T>
where
    A: Copy + Sync,
    T: Copy + Send + Sync + std::ops::AddAssign,
{
    let n = x.len();
    let y = &y[..n];
    let nb = n.div_ceil(VCHUNK);
    let group = |g: usize| -> ([T; CB], usize) {
        let b0 = g * CB;
        let cnt = (nb - b0).min(CB);
        let lo = b0 * VCHUNK;
        let mut acc = [zero; CB];
        if cnt == CB && lo + CB * VCHUNK <= n {
            let xs: [&[A]; CB] =
                std::array::from_fn(|l| &x[lo + l * VCHUNK..lo + (l + 1) * VCHUNK]);
            let ys: [&[A]; CB] =
                std::array::from_fn(|l| &y[lo + l * VCHUNK..lo + (l + 1) * VCHUNK]);
            for t in 0..VCHUNK {
                for ((a, xl), yl) in acc.iter_mut().zip(&xs).zip(&ys) {
                    *a += term(xl[t], yl[t]);
                }
            }
        } else {
            for (l, a) in acc.iter_mut().enumerate().take(cnt) {
                let s = lo + l * VCHUNK;
                let e = (s + VCHUNK).min(n);
                for (&p, &q) in x[s..e].iter().zip(&y[s..e]) {
                    *a += term(p, q);
                }
            }
        }
        (acc, cnt)
    };
    let groups = gen_map_chunks(nb.div_ceil(CB), par, group);
    let mut out = Vec::with_capacity(nb);
    for (acc, cnt) in groups {
        out.extend_from_slice(&acc[..cnt]);
    }
    out
}

/// Partial dots of chunk `[lo, hi)`: `h[2j] + i h[2j+1] = sum_i conj(v_j[i]) w[i]`, followed by the chunk's squared
/// norm of `w` (summed as `.sum()` does) when `norm`.
fn dots_chunk(v: &[&[c64]], w: &[c64], lo: usize, hi: usize, norm: bool, sel: Simd) -> Vec<f64> {
    let wc = &w[lo..hi];
    if let Some(s) = sel {
        let mut h = vec![0.0f64; 2 * v.len() + usize::from(norm)];
        for (j, vj) in v.iter().enumerate() {
            let d = lanes::dot(&vj[lo..hi], wc, s);
            h[2 * j] += d.re;
            h[2 * j + 1] += d.im;
        }
        if norm {
            h[2 * v.len()] = lanes::norm2(wc, s);
        }
        return h;
    }
    let mut s = vec![ZERO; v.len()];
    if few_large::<c64>(v.len(), w.len()) {
        dots_one_by_one(v, w, lo, hi, &mut s);
    } else {
        dots_blocked(v, wc, lo, &mut s);
    }
    let mut h = vec![0.0f64; 2 * v.len() + usize::from(norm)];
    for (j, sj) in s.iter().enumerate() {
        h[2 * j] += sj.re;
        h[2 * j + 1] += sj.im;
    }
    if norm {
        h[2 * v.len()] = norm2_chunk(wc);
    }
    h
}

/// Local parts of `h_j = <V_j, w>` for every vector of `v`, as interleaved (re, im), and with `norm` the local squared
/// norm of `w` after them (from the same sweep over each chunk).
fn local_dots_impl(sel: Simd, v: &[&[c64]], w: &[c64], par: bool, norm: bool) -> Vec<f64> {
    let n = w.len();
    let nv = 2 * v.len();
    if n <= VCHUNK {
        let mut h = dots_chunk(v, w, 0, n, false, sel);
        if norm {
            // one chunk (in cache): the same sum as `local_norm2`
            h.push(local_norm2_with(sel, w, par));
        }
        return h;
    }
    let nb = n.div_ceil(VCHUNK);
    let parts = gen_map_chunks(nb, par, |b| {
        dots_chunk(v, w, b * VCHUNK, ((b + 1) * VCHUNK).min(n), norm, sel)
    });
    let mut h = parts.iter().fold(vec![0.0; nv], |mut a, b| {
        a.iter_mut().zip(&b[..nv]).for_each(|(x, y)| *x += y);
        a
    });
    if norm {
        h.push(parts.iter().map(|b| b[nv]).sum());
    }
    h
}

/// Local parts of `h_j = <V_j, w>` for every vector of `v`, as interleaved (re, im), in variant `sel`.
pub(crate) fn local_dots(sel: Simd, v: &[&[c64]], w: &[c64], par: bool) -> Vec<f64> {
    local_dots_impl(sel, v, w, par, false)
}

/// Squared norm of one chunk.
fn norm2_chunk(c: &[c64]) -> f64 {
    c.iter().map(|x| x.norm_sqr()).sum::<f64>()
}

/// Local squared norm `sum |w_i|^2`, in variant `sel`.
pub(crate) fn local_norm2(sel: Simd, w: &[c64], par: bool) -> f64 {
    local_norm2_with(sel, w, par)
}

/// [`local_norm2`] in variant `sel`.
fn local_norm2_with(sel: Simd, w: &[c64], par: bool) -> f64 {
    if let Some(s) = sel {
        let parts = gen_map_chunks(w.len().div_ceil(VCHUNK), par, |b| {
            lanes::norm2(&w[chunk_range(b, w.len())], s)
        });
        return parts.iter().sum();
    }
    let parts = chunk_partials(w, w, sum_zero(), par, |x, _| x.norm_sqr());
    parts.iter().sum()
}

/// Local dots and the local squared norm of `w`, in one sweep (`Reorth::Adaptive`): `2 nv + 1` values.
pub(crate) fn local_dots_norm(sel: Simd, v: &[&[c64]], w: &[c64], par: bool) -> Vec<f64> {
    local_dots_impl(sel, v, w, par, true)
}

/// The selection of the solvers without a `simd` option (the `LAMELLAR_SOLVERS_SIMD` override, else the default
/// kernels).
pub(crate) fn env_sel() -> Simd {
    simd()
}

/// Local part of `Re <x, y>`, in chunk order.
pub(crate) fn local_re_dot(x: &[c64], y: &[c64]) -> f64 {
    local_re_dot_with(simd(), x, y)
}

/// [`local_re_dot`] in variant `sel`.
fn local_re_dot_with(sel: Simd, x: &[c64], y: &[c64]) -> f64 {
    let n = x.len().min(y.len());
    if let Some(s) = sel {
        let parts: Vec<f64> = (0..n.div_ceil(VCHUNK))
            .map(|b| {
                let r = chunk_range(b, n);
                lanes::re_dot(&x[r.clone()], &y[r], s)
            })
            .collect();
        return parts.iter().sum();
    }
    let parts = chunk_partials(&x[..n], &y[..n], sum_zero(), false, |p, q| {
        (p.conj() * q).re
    });
    parts.iter().sum()
}

/// Run `work(b, chunk_b)` over the chunks of `out`, in parallel with `par`.
fn for_chunks_mut(out: &mut [c64], par: bool, work: impl Fn((usize, &mut [c64])) + Sync + Send) {
    gen_chunks_mut(out, par, work);
}

/// `w -= sum_j h_j V_j` (`h` interleaved).
pub(crate) fn sub_comb(v: &[&[c64]], h: &[f64], w: &mut [c64], par: bool) {
    let nv = (h.len() / 2).min(v.len());
    let hc: Vec<c64> = (0..nv).map(|j| c64::new(h[2 * j], h[2 * j + 1])).collect();
    for_chunks_mut(w, par, |(b, wc)| {
        comb_blocked::<c64, false>(&v[..nv], &hc, wc, b * VCHUNK)
    });
}

/// `x /= s` element-wise.
pub(crate) fn scale_div(x: &mut [c64], s: f64, par: bool) {
    for_chunks_mut(x, par, |(_, c)| c.iter_mut().for_each(|z| *z /= s));
}

/// `out = w / s` element-wise.
pub(crate) fn div_into(out: &mut [c64], w: &[c64], s: f64, par: bool) {
    for_chunks_mut(out, par, |(b, c)| {
        let off = b * VCHUNK;
        let ws = &w[off..off + c.len()];
        for (o, &x) in c.iter_mut().zip(ws) {
            *o = x / s;
        }
    });
}

/// `out = beta0 sum_j c_j V_j`.
pub(crate) fn combine(v: &[&[c64]], c: &[c64], beta0: f64, out: &mut [c64], par: bool) {
    for_chunks_mut(out, par, |(b, oc)| {
        let off = b * VCHUNK;
        for (t, o) in oc.iter_mut().enumerate() {
            let mut s = ZERO;
            for (j, vj) in v.iter().take(c.len()).enumerate() {
                s += vj[off + t] * c[j];
            }
            *o = s * beta0;
        }
    });
}

/// `psi = beta0 sum_j c_j V_j` in place, where `psi` holds `V_0` and `rest` holds `V_1, V_2, ...`: the same arithmetic,
/// in the same order, as [`combine`] (each element of `V_0` is read before it is overwritten).
pub(crate) fn combine_into_v0(
    psi: &mut [c64],
    rest: &[Vec<c64>],
    c: &[c64],
    beta0: f64,
    par: bool,
) {
    if c.is_empty() {
        return;
    }
    for_chunks_mut(psi, par, |(b, oc)| {
        let off = b * VCHUNK;
        for (t, o) in oc.iter_mut().enumerate() {
            let mut s = ZERO;
            s += *o * c[0];
            for (j, vj) in rest.iter().take(c.len() - 1).enumerate() {
                s += vj[off + t] * c[j + 1];
            }
            *o = s * beta0;
        }
    });
}

// ------------------------------------------------------------------------------------------------ generic kernels

/// The crate-private local kernels of the `linear` and `time` modules: every local vector operation of those solvers
/// goes through this trait, implemented for host slices by [`Host`] and [`HostWith`], so that a device
/// implementation can be added later. Being private, it can change freely until such an implementation proves its
/// shape.
///
/// Reductions follow the krylov rule: partial sums over chunks of [`VCHUNK`] elements, added in chunk order, so the
/// result does not depend on `par` or the thread count. Element-wise operations give the same bits either way.
pub(crate) trait Kernels<S: Scalar> {
    /// A zeroed vector of `len` elements.
    fn alloc(&self, len: usize) -> Vec<S>;
    /// `x[i] = v`.
    fn fill(&self, x: &mut [S], v: S, par: bool);
    /// `dst = src`.
    fn copy(&self, dst: &mut [S], src: &[S], par: bool);
    /// `y += a x`.
    fn axpy(&self, a: S, x: &[S], y: &mut [S], par: bool);
    /// `y = x + a y`.
    fn xpay(&self, x: &[S], a: S, y: &mut [S], par: bool);
    /// `y_i <- a y_i + s x_i` for each `(a, s)` of `chain` in order, per element (one pass).
    fn affine_chain(&self, chain: &[(S, S)], x: &[S], y: &mut [S], par: bool);
    /// `x *= a` for a real `a`.
    fn scale_real(&self, a: f64, x: &mut [S], par: bool);
    /// `out = d .* x`.
    fn mul_into(&self, d: &[S], x: &[S], out: &mut [S], par: bool);
    /// `r = b - r` (in place: `r` holds `A x` on entry).
    fn rsub(&self, b: &[S], r: &mut [S], par: bool);
    /// Local part of `<x, y> = sum conj(x_i) y_i`.
    fn local_dot(&self, x: &[S], y: &[S], par: bool) -> S;
    /// Local part of `x^T y = sum x_i y_i` (unconjugated).
    fn local_dotu(&self, x: &[S], y: &[S], par: bool) -> S;
    /// Local part of `|x|^2`.
    fn local_norm2(&self, x: &[S], par: bool) -> f64;
    /// Local parts of `<v_j, w>` for every `v_j` (`out.len() == v.len()`).
    fn local_dots(&self, v: &[&[S]], w: &[S], par: bool, out: &mut [S]);
    /// `w -= sum_j c_j v_j`.
    fn sub_comb(&self, v: &[&[S]], c: &[S], w: &mut [S], par: bool);
    /// `x += sum_j c_j v_j`.
    fn add_comb(&self, v: &[&[S]], c: &[S], x: &mut [S], par: bool);
}

/// The host implementation of [`Kernels`], for the solvers without a `simd` option: the reductions in the
/// `LAMELLAR_SOLVERS_SIMD` override when it is set, else the default kernels.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Host;

/// The host implementation of [`Kernels`] with the reductions in a given variant (`None`: the default kernels).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct HostWith(pub Simd);

/// Run `work(b, chunk_b)` over the [`VCHUNK`] chunks of `out`, in parallel with `par`.
fn gen_chunks_mut<S: Scalar>(
    out: &mut [S],
    par: bool,
    work: impl Fn((usize, &mut [S])) + Sync + Send,
) {
    if use_par(par) {
        #[cfg(feature = "rayon")]
        out.par_chunks_mut(VCHUNK).enumerate().for_each(work);
        #[cfg(not(feature = "rayon"))]
        out.chunks_mut(VCHUNK).enumerate().for_each(work);
    } else {
        out.chunks_mut(VCHUNK).enumerate().for_each(work);
    }
}

/// `f(b)` for every chunk index `b < nb`, collected in chunk order (in parallel with `par`).
fn gen_map_chunks<T: Send>(nb: usize, par: bool, f: impl Fn(usize) -> T + Sync + Send) -> Vec<T> {
    if use_par(par) {
        #[cfg(feature = "rayon")]
        {
            (0..nb).into_par_iter().map(f).collect()
        }
        #[cfg(not(feature = "rayon"))]
        {
            (0..nb).map(f).collect()
        }
    } else {
        (0..nb).map(f).collect()
    }
}

/// The result of a chunked reduction from its per-chunk results: one chunk (or none: `zero`) is the result itself,
/// more are added to `zero` in chunk order.
fn reduce_parts<T: Copy + std::ops::Add<Output = T>>(n: usize, zero: T, parts: Vec<T>) -> T {
    if n <= VCHUNK {
        parts.first().copied().unwrap_or(zero)
    } else {
        parts.into_iter().fold(zero, |a, b| a + b)
    }
}

/// [`Kernels::local_dot`] (`conj`) or [`Kernels::local_dotu`] of [`Host`] in variant `sel`.
fn gen_dot_with<S: Scalar>(sel: Simd, x: &[S], y: &[S], par: bool, conj: bool) -> S {
    let n = x.len();
    if let Some(s) = sel {
        let y = &y[..n];
        let parts = gen_map_chunks(n.div_ceil(VCHUNK), par, |b| {
            let r = chunk_range(b, n);
            if conj {
                lanes::dot(&x[r.clone()], &y[r], s)
            } else {
                lanes::dotu(&x[r.clone()], &y[r], s)
            }
        });
        return reduce_parts(n, S::zero(), parts);
    }
    let parts = if conj {
        chunk_partials(x, y, S::zero(), par, |p, q| p.conj() * q)
    } else {
        chunk_partials(x, y, S::zero(), par, |p, q| p * q)
    };
    reduce_parts(n, S::zero(), parts)
}

/// [`Kernels::local_norm2`] of [`Host`] in variant `sel`.
fn gen_norm2_with<S: Scalar>(sel: Simd, x: &[S], par: bool) -> f64 {
    let n = x.len();
    if let Some(s) = sel {
        let parts = gen_map_chunks(n.div_ceil(VCHUNK), par, |b| {
            lanes::norm2(&x[chunk_range(b, n)], s)
        });
        return reduce_parts(n, 0.0, parts);
    }
    let parts = chunk_partials(x, x, 0.0, par, |p, _| p.abs2());
    reduce_parts(n, 0.0, parts)
}

/// [`Kernels::local_dots`] of [`Host`] in variant `sel`.
#[allow(clippy::needless_range_loop)]
fn gen_dots_with<S: Scalar>(sel: Simd, v: &[&[S]], w: &[S], par: bool, out: &mut [S]) {
    let n = w.len();
    let k = v.len().min(out.len());
    let v = &v[..k];
    let chunk = |lo: usize, hi: usize| -> Vec<S> {
        let mut s = vec![S::zero(); k];
        if let Some(sl) = sel {
            for (sj, vj) in s.iter_mut().zip(v) {
                *sj = lanes::dot(&vj[lo..hi], &w[lo..hi], sl);
            }
            return s;
        }
        if few_large::<S>(k, n) {
            // the loop of the generic kernels before the blocking, as it was written
            for (j, sj) in s.iter_mut().enumerate() {
                let mut a = S::zero();
                for i in lo..hi {
                    a += v[j][i].conj() * w[i];
                }
                *sj = a;
            }
        } else {
            dots_blocked(v, &w[lo..hi], lo, &mut s);
        }
        s
    };
    let total = if n <= VCHUNK {
        chunk(0, n)
    } else {
        let nb = n.div_ceil(VCHUNK);
        let parts = gen_map_chunks(nb, par, |b| chunk(b * VCHUNK, ((b + 1) * VCHUNK).min(n)));
        parts.into_iter().fold(vec![S::zero(); k], |mut a, b| {
            a.iter_mut().zip(b).for_each(|(x, y)| *x += y);
            a
        })
    };
    out[..k].copy_from_slice(&total);
}

impl<S: Scalar> Kernels<S> for HostWith {
    fn alloc(&self, len: usize) -> Vec<S> {
        vec![S::zero(); len]
    }
    fn fill(&self, x: &mut [S], v: S, par: bool) {
        gen_chunks_mut(x, par, |(_, c)| c.fill(v));
    }
    fn copy(&self, dst: &mut [S], src: &[S], par: bool) {
        gen_chunks_mut(dst, par, |(b, c)| {
            let off = b * VCHUNK;
            c.copy_from_slice(&src[off..off + c.len()]);
        });
    }
    fn axpy(&self, a: S, x: &[S], y: &mut [S], par: bool) {
        gen_chunks_mut(y, par, |(b, c)| {
            let off = b * VCHUNK;
            let len = c.len();
            for (e, &xi) in c.iter_mut().zip(&x[off..off + len]) {
                *e += a * xi;
            }
        });
    }
    fn xpay(&self, x: &[S], a: S, y: &mut [S], par: bool) {
        gen_chunks_mut(y, par, |(b, c)| {
            let off = b * VCHUNK;
            let len = c.len();
            for (e, &xi) in c.iter_mut().zip(&x[off..off + len]) {
                *e = xi + a * *e;
            }
        });
    }
    fn affine_chain(&self, chain: &[(S, S)], x: &[S], y: &mut [S], par: bool) {
        if chain.is_empty() {
            return;
        }
        // as a zip: elements past the shorter slice are left alone
        let n = x.len().min(y.len());
        // the same per-element expressions, innermost pair first; chains of one and two pairs (a shift, and a
        // shift of a shift such as a theta system) get straight-line loops the compiler can vectorize
        gen_chunks_mut(&mut y[..n], par, |(b, c)| {
            let off = b * VCHUNK;
            let xs = &x[off..off + c.len()];
            match *chain {
                [(a, s)] => c
                    .iter_mut()
                    .zip(xs)
                    .for_each(|(e, &xi)| *e = a * *e + s * xi),
                [(a1, s1), (a2, s2)] => c.iter_mut().zip(xs).for_each(|(e, &xi)| {
                    let t = a1 * *e + s1 * xi;
                    *e = a2 * t + s2 * xi;
                }),
                _ => c.iter_mut().zip(xs).for_each(|(e, &xi)| {
                    for &(a, s) in chain {
                        *e = a * *e + s * xi;
                    }
                }),
            }
        });
    }
    fn scale_real(&self, a: f64, x: &mut [S], par: bool) {
        gen_chunks_mut(x, par, |(_, c)| {
            c.iter_mut().for_each(|e| *e = e.mul_real(a))
        });
    }
    fn mul_into(&self, d: &[S], x: &[S], out: &mut [S], par: bool) {
        gen_chunks_mut(out, par, |(b, c)| {
            let (off, len) = (b * VCHUNK, c.len());
            for ((e, &di), &xi) in c.iter_mut().zip(&d[off..off + len]).zip(&x[off..off + len]) {
                *e = di * xi;
            }
        });
    }
    fn rsub(&self, bv: &[S], r: &mut [S], par: bool) {
        gen_chunks_mut(r, par, |(b, c)| {
            let off = b * VCHUNK;
            let len = c.len();
            for (e, &bi) in c.iter_mut().zip(&bv[off..off + len]) {
                *e = bi - *e;
            }
        });
    }
    fn local_dot(&self, x: &[S], y: &[S], par: bool) -> S {
        gen_dot_with(self.0, x, y, par, true)
    }
    fn local_dotu(&self, x: &[S], y: &[S], par: bool) -> S {
        gen_dot_with(self.0, x, y, par, false)
    }
    fn local_norm2(&self, x: &[S], par: bool) -> f64 {
        gen_norm2_with(self.0, x, par)
    }
    fn local_dots(&self, v: &[&[S]], w: &[S], par: bool, out: &mut [S]) {
        gen_dots_with(self.0, v, w, par, out)
    }
    fn sub_comb(&self, v: &[&[S]], c: &[S], w: &mut [S], par: bool) {
        gen_chunks_mut(w, par, |(b, wc)| {
            comb_blocked::<S, false>(v, c, wc, b * VCHUNK)
        });
    }
    fn add_comb(&self, v: &[&[S]], c: &[S], x: &mut [S], par: bool) {
        gen_chunks_mut(x, par, |(b, xc)| {
            comb_blocked::<S, true>(v, c, xc, b * VCHUNK)
        });
    }
}

/// [`Host`] is [`HostWith`] in the process-wide selection.
impl<S: Scalar> Kernels<S> for Host {
    fn alloc(&self, len: usize) -> Vec<S> {
        <HostWith as Kernels<S>>::alloc(&HostWith(None), len)
    }
    fn fill(&self, x: &mut [S], v: S, par: bool) {
        HostWith(None).fill(x, v, par)
    }
    fn copy(&self, dst: &mut [S], src: &[S], par: bool) {
        HostWith(None).copy(dst, src, par)
    }
    fn axpy(&self, a: S, x: &[S], y: &mut [S], par: bool) {
        HostWith(None).axpy(a, x, y, par)
    }
    fn xpay(&self, x: &[S], a: S, y: &mut [S], par: bool) {
        HostWith(None).xpay(x, a, y, par)
    }
    fn affine_chain(&self, chain: &[(S, S)], x: &[S], y: &mut [S], par: bool) {
        HostWith(None).affine_chain(chain, x, y, par)
    }
    fn scale_real(&self, a: f64, x: &mut [S], par: bool) {
        HostWith(None).scale_real(a, x, par)
    }
    fn mul_into(&self, d: &[S], x: &[S], out: &mut [S], par: bool) {
        HostWith(None).mul_into(d, x, out, par)
    }
    fn rsub(&self, b: &[S], r: &mut [S], par: bool) {
        HostWith(None).rsub(b, r, par)
    }
    fn local_dot(&self, x: &[S], y: &[S], par: bool) -> S {
        HostWith(simd()).local_dot(x, y, par)
    }
    fn local_dotu(&self, x: &[S], y: &[S], par: bool) -> S {
        HostWith(simd()).local_dotu(x, y, par)
    }
    fn local_norm2(&self, x: &[S], par: bool) -> f64 {
        HostWith(simd()).local_norm2(x, par)
    }
    fn local_dots(&self, v: &[&[S]], w: &[S], par: bool, out: &mut [S]) {
        HostWith(simd()).local_dots(v, w, par, out)
    }
    fn sub_comb(&self, v: &[&[S]], c: &[S], w: &mut [S], par: bool) {
        HostWith(None).sub_comb(v, c, w, par)
    }
    fn add_comb(&self, v: &[&[S]], c: &[S], x: &mut [S], par: bool) {
        HostWith(None).add_comb(v, c, x, par)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vecs(n: usize, k: usize) -> Vec<Vec<c64>> {
        (0..k)
            .map(|j| {
                (0..n)
                    .map(|i| {
                        let x = ((i * 7919 + j * 104729) % 1000) as f64 / 1000.0 - 0.5;
                        let y = ((i * 6007 + j * 31337) % 997) as f64 / 997.0 - 0.5;
                        c64::new(x, y)
                    })
                    .collect()
            })
            .collect()
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn par_does_not_change_bits() {
        for &n in &[0, 1, VCHUNK - 1, VCHUNK, VCHUNK + 1, 5 * VCHUNK + 17] {
            let v = vecs(n, 4);
            let vr: Vec<&[c64]> = v[..3].iter().map(|x| x.as_slice()).collect();
            let w = &v[3];
            for threads in [1, 2, 3, 8] {
                let pool = rayon::ThreadPoolBuilder::new()
                    .num_threads(threads)
                    .build()
                    .unwrap();
                let (a, b) =
                    pool.install(|| (local_dots(None, &vr, w, true), local_norm2(None, w, true)));
                let (c, d) = (local_dots(None, &vr, w, false), local_norm2(None, w, false));
                assert_eq!(
                    a.iter().map(|x| x.to_bits()).collect::<Vec<_>>(),
                    c.iter().map(|x| x.to_bits()).collect::<Vec<_>>()
                );
                assert_eq!(b.to_bits(), d.to_bits());
                let mut w1 = w.clone();
                let mut w2 = w.clone();
                pool.install(|| sub_comb(&vr, &a, &mut w1, true));
                sub_comb(&vr, &a, &mut w2, false);
                assert_eq!(w1, w2);
            }
        }
    }

    #[test]
    fn combine_in_place_matches_combine() {
        let n = 3 * VCHUNK + 5;
        let v = vecs(n, 4);
        let c = [
            c64::new(0.3, -0.1),
            c64::new(-0.2, 0.5),
            c64::new(0.7, 0.0),
            c64::new(0.01, 0.02),
        ];
        let refs: Vec<&[c64]> = v.iter().map(|x| x.as_slice()).collect();
        let mut out = vec![ZERO; n];
        combine(&refs, &c, 1.5, &mut out, true);
        let mut psi = v[0].clone();
        combine_into_v0(&mut psi, &v[1..], &c, 1.5, false);
        assert_eq!(out, psi);
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn generic_kernels_par_does_not_change_bits() {
        let n = 3 * VCHUNK + 11;
        let v = vecs(n, 3);
        let vr: Vec<&[c64]> = v[..2].iter().map(|x| x.as_slice()).collect();
        let w = &v[2];
        let k = Host;
        let mut d0 = [ZERO; 2];
        Kernels::<c64>::local_dots(&k, &vr, w, false, &mut d0);
        let n0 = Kernels::<c64>::local_norm2(&k, w, false);
        let u0 = Kernels::<c64>::local_dotu(&k, &v[0], w, false);
        for threads in [1, 2, 5] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap();
            let (d1, n1, u1) = pool.install(|| {
                let mut d1 = [ZERO; 2];
                Kernels::<c64>::local_dots(&k, &vr, w, true, &mut d1);
                (
                    d1,
                    Kernels::<c64>::local_norm2(&k, w, true),
                    Kernels::<c64>::local_dotu(&k, &v[0], w, true),
                )
            });
            assert!(crate::scalar::slices_bits_eq(&d0, &d1));
            assert_eq!(n0.to_bits(), n1.to_bits());
            assert!(u0.bits_eq(u1));
        }
        // the conjugated dot of a vector with itself is its squared norm (the same chunk order)
        let d = Kernels::<c64>::local_dot(&k, w, w, false);
        assert!((d.re - n0).abs() <= 1e-12 * n0 && d.im.abs() <= 1e-12 * n0);
    }
}
