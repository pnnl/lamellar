//! The crate-private local kernels of the grid code (a private trait, so that a device backend can be added later
//! without changing the public API): halo packing and the stencil interior loop go through [`GridKernels`], implemented
//! for host slices by [`HostGrid`]. Private, so its shape can change until a device implementation proves it.

#![forbid(unsafe_code)]

use crate::grid::field::strides;
use crate::stencil::Stencil;
use lamellar_solvers::Scalar;
#[cfg(feature = "rayon")]
use rayon::prelude::*;

/// Local grid kernels.
pub(crate) trait GridKernels {
    /// Pack the sub-box `lo <= i < hi` of a block of extents `ext` (`cols` scalars per point, row-major) into
    /// `out` as words (`S::WORDS` per scalar), row-major.
    #[allow(clippy::too_many_arguments)]
    #[cfg_attr(not(feature = "lamellar"), allow(dead_code))]
    fn pack<S: Scalar, const D: usize>(
        &self,
        x: &[S],
        ext: [usize; D],
        cols: usize,
        lo: [usize; D],
        hi: [usize; D],
        out: &mut [f64],
    );

    /// `y = post(k, stencil(x), x)` on the interior sub-box `lo <= i < hi` (every tap inside the block), `cols`
    /// columns, with `k` the point's local index (`post` is applied at the store: a point-wise operation of the
    /// caller fused into the stencil pass); `origin` is the grid index of the block's first point. With `par`, rows
    /// of the first dimension run on the rayon pool (point-wise: the same bits).
    #[allow(clippy::too_many_arguments)]
    fn interior<S: Scalar, St: Stencil<S, D>, P: Fn(usize, S, S) -> S + Sync, const D: usize>(
        &self,
        st: &St,
        x: &[S],
        y: &mut [S],
        ext: [usize; D],
        cols: usize,
        origin: [u64; D],
        lo: [usize; D],
        hi: [usize; D],
        par: bool,
        post: &P,
    );
}

/// The host implementation.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct HostGrid;

impl GridKernels for HostGrid {
    fn pack<S: Scalar, const D: usize>(
        &self,
        x: &[S],
        ext: [usize; D],
        cols: usize,
        lo: [usize; D],
        hi: [usize; D],
        out: &mut [f64],
    ) {
        if D == 0 || (0..D).any(|d| lo[d] >= hi[d]) {
            return;
        }
        let st = strides(ext);
        let run = (hi[D - 1] - lo[D - 1]) * cols;
        let mut k = 0usize;
        let mut w = [0.0f64; 2];
        let mut rlo = lo;
        let mut rhi = hi;
        rlo[D - 1] = 0;
        rhi[D - 1] = 1;
        crate::grid::field::for_each_index(rlo, rhi, |i| {
            let mut base = lo[D - 1] * st[D - 1];
            for d in 0..D - 1 {
                base += i[d] * st[d];
            }
            for v in &x[base * cols..base * cols + run] {
                v.to_words(&mut w);
                out[k..k + S::WORDS].copy_from_slice(&w[..S::WORDS]);
                k += S::WORDS;
            }
        });
    }

    fn interior<S: Scalar, St: Stencil<S, D>, P: Fn(usize, S, S) -> S + Sync, const D: usize>(
        &self,
        st: &St,
        x: &[S],
        y: &mut [S],
        ext: [usize; D],
        cols: usize,
        origin: [u64; D],
        lo: [usize; D],
        hi: [usize; D],
        par: bool,
        post: &P,
    ) {
        if D == 0 || (0..D).any(|d| lo[d] >= hi[d]) {
            return;
        }
        let sd = strides(ext);
        let row = sd[0] * cols;
        let rows = |i0: usize, yr: &mut [S]| {
            if i0 < lo[0] || i0 >= hi[0] {
                return;
            }
            let mut l = lo;
            let mut h = hi;
            l[0] = i0;
            h[0] = i0 + 1;
            crate::grid::field::for_each_index(l, h, |i| {
                let mut k = 0usize;
                for d in 0..D {
                    k += i[d] * sd[d];
                }
                let gi: [usize; D] = std::array::from_fn(|d| origin[d] as usize + i[d]);
                let local = k - i0 * sd[0];
                for c in 0..cols {
                    let v = st.point(gi, |off| {
                        let mut kk = k as isize;
                        for d in 0..D {
                            kk += off[d] * sd[d] as isize;
                        }
                        x[kk as usize * cols + c]
                    });
                    yr[local * cols + c] = post(k, v, x[k * cols + c]);
                }
            });
        };
        let _ = par;
        #[cfg(feature = "rayon")]
        if par {
            y.par_chunks_mut(row.max(1))
                .enumerate()
                .for_each(|(i0, yr)| rows(i0, yr));
            return;
        }
        y.chunks_mut(row.max(1))
            .enumerate()
            .for_each(|(i0, yr)| rows(i0, yr));
    }
}
