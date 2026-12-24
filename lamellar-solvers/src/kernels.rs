//! Fixed-order local vector kernels of the Lanczos process.
//!
//! Every reduction is split into chunks of [`VCHUNK`] elements; the partial sums of the chunks are added in chunk
//! order. With `par` (and the `rayon` feature) the chunks are computed on the caller's current rayon pool; the result
//! does not depend on the thread count or the schedule, nor on `par`. The element-wise kernels have no reduction and
//! give the same bits either way.

#![forbid(unsafe_code)]

use crate::scalar::Scalar;
use crate::{VCHUNK, c64};
#[cfg(feature = "rayon")]
use rayon::prelude::*;

const ZERO: c64 = c64::new(0.0, 0.0);

/// Whether to use the rayon pool.
#[inline]
fn use_par(par: bool) -> bool {
    cfg!(feature = "rayon") && par
}

/// Partial dots of chunk `[lo, hi)`: `h[2j] + i h[2j+1] = sum_i conj(v_j[i]) w[i]`.
fn dots_chunk(v: &[&[c64]], w: &[c64], lo: usize, hi: usize) -> Vec<f64> {
    let mut h = vec![0.0f64; 2 * v.len()];
    for (j, vj) in v.iter().enumerate() {
        let mut s = ZERO;
        for i in lo..hi {
            s += vj[i].conj() * w[i];
        }
        h[2 * j] += s.re;
        h[2 * j + 1] += s.im;
    }
    h
}

/// Local parts of `h_j = <V_j, w>` for every vector of `v`, as interleaved (re, im).
pub(crate) fn local_dots(v: &[&[c64]], w: &[c64], par: bool) -> Vec<f64> {
    let n = w.len();
    if n <= VCHUNK {
        return dots_chunk(v, w, 0, n);
    }
    let nb = n.div_ceil(VCHUNK);
    let chunk = |b: usize| dots_chunk(v, w, b * VCHUNK, ((b + 1) * VCHUNK).min(n));
    let parts: Vec<Vec<f64>> = if use_par(par) {
        #[cfg(feature = "rayon")]
        {
            (0..nb).into_par_iter().map(chunk).collect()
        }
        #[cfg(not(feature = "rayon"))]
        {
            (0..nb).map(chunk).collect()
        }
    } else {
        (0..nb).map(chunk).collect()
    };
    parts.iter().fold(vec![0.0; 2 * v.len()], |mut a, b| {
        a.iter_mut().zip(b).for_each(|(x, y)| *x += y);
        a
    })
}

/// Squared norm of one chunk.
fn norm2_chunk(c: &[c64]) -> f64 {
    c.iter().map(|x| x.norm_sqr()).sum::<f64>()
}

/// Local squared norm `sum |w_i|^2`.
pub(crate) fn local_norm2(w: &[c64], par: bool) -> f64 {
    let parts: Vec<f64> = if use_par(par) {
        #[cfg(feature = "rayon")]
        {
            w.par_chunks(VCHUNK).map(norm2_chunk).collect()
        }
        #[cfg(not(feature = "rayon"))]
        {
            w.chunks(VCHUNK).map(norm2_chunk).collect()
        }
    } else {
        w.chunks(VCHUNK).map(norm2_chunk).collect()
    };
    parts.iter().sum()
}

/// Local dots and the local squared norm of `w`, in one sweep (`Reorth::Adaptive`): `2 nv + 1` values.
pub(crate) fn local_dots_norm(v: &[&[c64]], w: &[c64], par: bool) -> Vec<f64> {
    let mut h = local_dots(v, w, par);
    h.push(local_norm2(w, par));
    h
}

/// Local part of `Re <x, y>`, in chunk order.
pub(crate) fn local_re_dot(x: &[c64], y: &[c64]) -> f64 {
    let parts: Vec<f64> = x
        .chunks(VCHUNK)
        .zip(y.chunks(VCHUNK))
        .map(|(a, b)| a.iter().zip(b).map(|(p, q)| (p.conj() * q).re).sum::<f64>())
        .collect();
    parts.iter().sum()
}

/// Run `work(b, chunk_b)` over the chunks of `out`, in parallel with `par`.
fn for_chunks_mut(out: &mut [c64], par: bool, work: impl Fn((usize, &mut [c64])) + Sync + Send) {
    if use_par(par) {
        #[cfg(feature = "rayon")]
        out.par_chunks_mut(VCHUNK).enumerate().for_each(work);
        #[cfg(not(feature = "rayon"))]
        out.chunks_mut(VCHUNK).enumerate().for_each(work);
    } else {
        out.chunks_mut(VCHUNK).enumerate().for_each(work);
    }
}

/// `w -= sum_j h_j V_j` (`h` interleaved).
pub(crate) fn sub_comb(v: &[&[c64]], h: &[f64], w: &mut [c64], par: bool) {
    let nv = (h.len() / 2).min(v.len());
    let hc: Vec<c64> = (0..nv).map(|j| c64::new(h[2 * j], h[2 * j + 1])).collect();
    for_chunks_mut(w, par, |(b, wc)| {
        let off = b * VCHUNK;
        for (j, vj) in v.iter().take(nv).enumerate() {
            let hj = hc[j];
            for (t, x) in wc.iter_mut().enumerate() {
                *x -= vj[off + t] * hj;
            }
        }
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
        for (t, o) in c.iter_mut().enumerate() {
            *o = w[off + t] / s;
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

/// The crate-private local kernels of the `linear` and `time` modules (a private trait, so that a device backend can be
/// added later without changing the public API): every local vector operation of those solvers goes through this trait,
/// implemented for host slices by [`Host`]. Being private, it can change freely until a device implementation proves
/// its shape.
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

/// The host implementation of [`Kernels`].
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Host;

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

/// A chunked reduction of `f(lo, hi)` over the chunks of `0..n`, added in chunk order.
fn gen_reduce<T: Send + Copy + std::ops::Add<Output = T>>(
    n: usize,
    zero: T,
    par: bool,
    f: impl Fn(usize, usize) -> T + Sync + Send,
) -> T {
    if n <= VCHUNK {
        return f(0, n);
    }
    let nb = n.div_ceil(VCHUNK);
    let parts = gen_map_chunks(nb, par, |b| f(b * VCHUNK, ((b + 1) * VCHUNK).min(n)));
    parts.into_iter().fold(zero, |a, b| a + b)
}

impl<S: Scalar> Kernels<S> for Host {
    fn alloc(&self, len: usize) -> Vec<S> {
        vec![S::zero(); len]
    }
    fn fill(&self, x: &mut [S], v: S, par: bool) {
        gen_chunks_mut(x, par, |(_, c)| c.iter_mut().for_each(|e| *e = v));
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
            for (t, e) in c.iter_mut().enumerate() {
                *e += a * x[off + t];
            }
        });
    }
    fn xpay(&self, x: &[S], a: S, y: &mut [S], par: bool) {
        gen_chunks_mut(y, par, |(b, c)| {
            let off = b * VCHUNK;
            for (t, e) in c.iter_mut().enumerate() {
                *e = x[off + t] + a * *e;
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
            let off = b * VCHUNK;
            for (t, e) in c.iter_mut().enumerate() {
                *e = d[off + t] * x[off + t];
            }
        });
    }
    fn rsub(&self, bv: &[S], r: &mut [S], par: bool) {
        gen_chunks_mut(r, par, |(b, c)| {
            let off = b * VCHUNK;
            for (t, e) in c.iter_mut().enumerate() {
                *e = bv[off + t] - *e;
            }
        });
    }
    fn local_dot(&self, x: &[S], y: &[S], par: bool) -> S {
        gen_reduce(x.len(), S::zero(), par, |lo, hi| {
            let mut s = S::zero();
            for i in lo..hi {
                s += x[i].conj() * y[i];
            }
            s
        })
    }
    fn local_dotu(&self, x: &[S], y: &[S], par: bool) -> S {
        gen_reduce(x.len(), S::zero(), par, |lo, hi| {
            let mut s = S::zero();
            for i in lo..hi {
                s += x[i] * y[i];
            }
            s
        })
    }
    fn local_norm2(&self, x: &[S], par: bool) -> f64 {
        gen_reduce(x.len(), 0.0, par, |lo, hi| {
            let mut s = 0.0;
            for v in &x[lo..hi] {
                s += v.abs2();
            }
            s
        })
    }
    fn local_dots(&self, v: &[&[S]], w: &[S], par: bool, out: &mut [S]) {
        let n = w.len();
        let k = v.len().min(out.len());
        let chunk = |lo: usize, hi: usize| -> Vec<S> {
            (0..k)
                .map(|j| {
                    let mut s = S::zero();
                    for i in lo..hi {
                        s += v[j][i].conj() * w[i];
                    }
                    s
                })
                .collect()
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
    fn sub_comb(&self, v: &[&[S]], c: &[S], w: &mut [S], par: bool) {
        let k = v.len().min(c.len());
        gen_chunks_mut(w, par, |(b, wc)| {
            let off = b * VCHUNK;
            for j in 0..k {
                let cj = c[j];
                for (t, x) in wc.iter_mut().enumerate() {
                    *x -= v[j][off + t] * cj;
                }
            }
        });
    }
    fn add_comb(&self, v: &[&[S]], c: &[S], x: &mut [S], par: bool) {
        let k = v.len().min(c.len());
        gen_chunks_mut(x, par, |(b, xc)| {
            let off = b * VCHUNK;
            for j in 0..k {
                let cj = c[j];
                for (t, e) in xc.iter_mut().enumerate() {
                    *e += v[j][off + t] * cj;
                }
            }
        });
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
                let (a, b) = pool.install(|| (local_dots(&vr, w, true), local_norm2(w, true)));
                let (c, d) = (local_dots(&vr, w, false), local_norm2(w, false));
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
