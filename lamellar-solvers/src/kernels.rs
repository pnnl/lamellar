//! Fixed-order local vector kernels of the Lanczos process.
//!
//! Every reduction is split into chunks of [`VCHUNK`] elements; the partial sums of the chunks are added in chunk
//! order. With `par` (and the `rayon` feature) the chunks are computed on the caller's current rayon pool; the result
//! does not depend on the thread count or the schedule, nor on `par`. The element-wise kernels have no reduction and
//! give the same bits either way.

#![forbid(unsafe_code)]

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
}
