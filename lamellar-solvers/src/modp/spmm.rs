//! Block sparse products over a prime field: `Y = A X` and `X = A^T Y` for a block of `b` vectors stored row-major,
//! with lazy reduction ([`ModpValue`]).

#![forbid(unsafe_code)]

use super::field::{Barrett31, Mersenne61, Mont64, PrimeField};
use crate::sparse::{CsrMatrix, SmallInt, SparseError};

pub(crate) mod sealed {
    /// Seals [`super::ModpValue`].
    pub trait Sealed {}
    impl Sealed for i8 {}
    impl Sealed for i16 {}
    impl Sealed for i32 {}
    impl Sealed for u32 {}
    impl Sealed for u64 {}
}

/// A stored value that can multiply an element of `F` inside the lazy kernels. Sealed (review M4):
///
/// - concrete impls for each field's element type: `ModpValue<Barrett31> for u32`, `ModpValue<Mont64> for u64`,
///   `ModpValue<Mersenne61> for u64` (the value is an element of that field, in its representation);
/// - blanket impls `impl<F: PrimeField> ModpValue<F> for i8 / i16 / i32` (small integer coefficients, `|c| <= 2^15`).
///
/// The impls have distinct `Self` types or distinct `F`, so they do not overlap, and one [`SpmmModp`] impl serves them
/// all.
pub trait ModpValue<F: PrimeField>:
    Copy + Send + Sync + crate::sparse::SparseValue + sealed::Sealed
{
    /// Terms per accumulator for a matrix whose values are `vals` (field values: `lazy_terms`; small integers: from
    /// their max `|c|`).
    fn lazy_terms(f: &F, vals: &[Self]) -> u64;
    /// `acc + v * x`, unreduced.
    fn acc(f: &F, acc: F::Acc, v: Self, x: F::Elem) -> F::Acc;
    /// Reduce an accumulator of this value type.
    fn reduce(f: &F, acc: F::Acc) -> F::Elem;
    /// The value as a field element.
    fn elem(f: &F, v: Self) -> F::Elem;
    /// The value as an integer for matrix identities: the integer itself for small integers, the canonical residue
    /// for field elements.
    #[doc(hidden)]
    fn int_value(f: &F, v: Self) -> i64;
}

macro_rules! field_value {
    ($f:ty, $t:ty) => {
        impl ModpValue<$f> for $t {
            #[inline]
            fn lazy_terms(f: &$f, _vals: &[Self]) -> u64 {
                f.lazy_terms()
            }
            #[inline(always)]
            fn acc(
                f: &$f,
                acc: <$f as PrimeField>::Acc,
                v: Self,
                x: <$f as PrimeField>::Elem,
            ) -> <$f as PrimeField>::Acc {
                f.acc_mul_add(acc, v, x)
            }
            #[inline(always)]
            fn reduce(f: &$f, acc: <$f as PrimeField>::Acc) -> <$f as PrimeField>::Elem {
                f.acc_reduce(acc)
            }
            #[inline(always)]
            fn elem(_f: &$f, v: Self) -> <$f as PrimeField>::Elem {
                v
            }
            #[inline]
            fn int_value(f: &$f, v: Self) -> i64 {
                f.to_canonical(v) as i64
            }
        }
    };
}
field_value!(Barrett31, u32);
field_value!(Mont64, u64);
field_value!(Mersenne61, u64);

macro_rules! small_value {
    ($($t:ty),*) => {$(
        impl<F: PrimeField> ModpValue<F> for $t {
            #[inline]
            fn lazy_terms(f: &F, vals: &[Self]) -> u64 {
                let m = vals.iter().map(|v| (*v as i32).unsigned_abs()).max().unwrap_or(0);
                f.lazy_terms_small(m)
            }
            #[inline(always)]
            fn acc(f: &F, acc: F::Acc, v: Self, x: F::Elem) -> F::Acc {
                f.acc_add_small(acc, v.to_i32(), x)
            }
            #[inline(always)]
            fn reduce(f: &F, acc: F::Acc) -> F::Elem {
                f.acc_reduce_small(acc)
            }
            #[inline(always)]
            fn elem(f: &F, v: Self) -> F::Elem {
                f.from_i64(v as i64)
            }
            #[inline]
            fn int_value(_f: &F, v: Self) -> i64 {
                v as i64
            }
        }
    )*};
}
small_value!(i8, i16, i32);

impl CsrMatrix<i64> {
    /// Reduce mod `p`: entries mapped, duplicates summed, zeros mod `p` dropped (columns stay sorted).
    pub fn to_field<F: PrimeField>(&self, f: &F) -> CsrMatrix<F::Elem> {
        let mut out = CsrMatrix {
            nrows: self.nrows,
            ncols: self.ncols,
            indptr: Vec::with_capacity(self.nrows + 1),
            indices: Vec::with_capacity(self.indices.len()),
            vals: Vec::with_capacity(self.vals.len()),
        };
        out.indptr.push(0);
        let mut e: Vec<(u32, F::Elem)> = Vec::new();
        for i in 0..self.nrows {
            let (c, v) = self.row(i);
            e.clear();
            e.extend(c.iter().zip(v).map(|(&c, &v)| (c, f.from_i64(v))));
            e.sort_by_key(|x| x.0);
            let start = out.indices.len();
            for &(c, v) in &e {
                if out.indices.len() > start && out.indices.last() == Some(&c) {
                    if let Some(l) = out.vals.last_mut() {
                        *l = f.add(*l, v);
                    }
                } else {
                    out.indices.push(c);
                    out.vals.push(v);
                }
            }
            // drop zeros of this row
            let mut w = start;
            for k in start..out.indices.len() {
                if !f.is_zero(out.vals[k]) {
                    out.indices[w] = out.indices[k];
                    out.vals[w] = out.vals[k];
                    w += 1;
                }
            }
            out.indices.truncate(w);
            out.vals.truncate(w);
            out.indptr.push(w as u64);
        }
        out
    }
}

/// Rows per rayon task in the products (fixed, so the split never depends on the thread count).
#[cfg(feature = "rayon")]
const PAR_ROWS: usize = 1024;

/// `Y = A X` and `X = A^T Y` over `F`, for a block of `b` vectors stored row-major (`x.len() == ncols * b`,
/// `y.len() == nrows * b`). `b = 1` is plain SpMV. `par` uses the caller's rayon pool (fixed row chunks; ignored
/// without the `rayon` feature). Results are exact, so they never depend on `par` or the thread count.
pub trait SpmmModp<F: PrimeField> {
    /// `y = A x`.
    fn spmm(
        &self,
        f: &F,
        b: usize,
        x: &[F::Elem],
        y: &mut [F::Elem],
        par: bool,
    ) -> Result<(), SparseError>;
    /// `x = A^T y` without forming `A^T`: per-chunk partial outputs added mod `p` (exact, so the result does not
    /// depend on the partition of rows among threads). Costs one output buffer of `ncols * b` per chunk with `par`.
    fn spmm_t(
        &self,
        f: &F,
        b: usize,
        y: &[F::Elem],
        x: &mut [F::Elem],
        par: bool,
    ) -> Result<(), SparseError>;
}

/// Rows `rows` of `y = A x` into `ys` (`rows.len() * b`).
#[inline]
pub(crate) fn spmm_rows<F: PrimeField, V: ModpValue<F>>(
    a: &CsrMatrix<V>,
    f: &F,
    lazy: u64,
    b: usize,
    x: &[F::Elem],
    rows: std::ops::Range<usize>,
    ys: &mut [F::Elem],
) {
    let lazy = lazy.max(1) as usize;
    let mut acc = vec![f.acc_zero(); b];
    for (t, i) in rows.enumerate() {
        let (c, v) = a.row(i);
        let out = &mut ys[t * b..(t + 1) * b];
        out.fill(f.zero());
        for (cc, vv) in c.chunks(lazy).zip(v.chunks(lazy)) {
            acc.fill(f.acc_zero());
            for (&cj, &vj) in cc.iter().zip(vv) {
                let xr = &x[cj as usize * b..cj as usize * b + b];
                for k in 0..b {
                    acc[k] = V::acc(f, acc[k], vj, xr[k]);
                }
            }
            for k in 0..b {
                out[k] = f.add(out[k], V::reduce(f, acc[k]));
            }
        }
    }
}

/// `x += A[rows]^T y[rows]` (x: `ncols * b`, ys: `rows.len() * b`).
#[inline]
pub(crate) fn spmm_t_rows<F: PrimeField, V: ModpValue<F>>(
    a: &CsrMatrix<V>,
    f: &F,
    b: usize,
    ys: &[F::Elem],
    rows: std::ops::Range<usize>,
    x: &mut [F::Elem],
) {
    for (t, i) in rows.enumerate() {
        let (c, v) = a.row(i);
        let yr = &ys[t * b..(t + 1) * b];
        for (&cj, &vj) in c.iter().zip(v) {
            let e = V::elem(f, vj);
            let xr = &mut x[cj as usize * b..cj as usize * b + b];
            for k in 0..b {
                xr[k] = f.add(xr[k], f.mul(e, yr[k]));
            }
        }
    }
}

fn check_shape(what: &'static str, expected: usize, got: usize) -> Result<(), SparseError> {
    if expected == got {
        Ok(())
    } else {
        Err(SparseError::Shape {
            what,
            expected,
            got,
        })
    }
}

impl<F: PrimeField, V: ModpValue<F>> SpmmModp<F> for CsrMatrix<V> {
    fn spmm(
        &self,
        f: &F,
        b: usize,
        x: &[F::Elem],
        y: &mut [F::Elem],
        par: bool,
    ) -> Result<(), SparseError> {
        check_shape("x", self.ncols * b, x.len())?;
        check_shape("y", self.nrows * b, y.len())?;
        if b == 0 {
            return Ok(());
        }
        let lazy = V::lazy_terms(f, &self.vals);
        #[cfg(feature = "rayon")]
        if par {
            use rayon::prelude::*;
            y.par_chunks_mut(PAR_ROWS * b)
                .enumerate()
                .for_each(|(ci, ys)| {
                    let r0 = ci * PAR_ROWS;
                    let r1 = r0 + ys.len() / b;
                    spmm_rows(self, f, lazy, b, x, r0..r1, ys);
                });
            return Ok(());
        }
        let _ = par;
        spmm_rows(self, f, lazy, b, x, 0..self.nrows, y);
        Ok(())
    }

    fn spmm_t(
        &self,
        f: &F,
        b: usize,
        y: &[F::Elem],
        x: &mut [F::Elem],
        par: bool,
    ) -> Result<(), SparseError> {
        check_shape("y", self.nrows * b, y.len())?;
        check_shape("x", self.ncols * b, x.len())?;
        x.fill(f.zero());
        if b == 0 {
            return Ok(());
        }
        #[cfg(feature = "rayon")]
        if par && self.nrows > PAR_ROWS {
            use rayon::prelude::*;
            let nchunks = self.nrows.div_ceil(PAR_ROWS);
            let parts: Vec<Vec<F::Elem>> = (0..nchunks)
                .into_par_iter()
                .map(|ci| {
                    let r0 = ci * PAR_ROWS;
                    let r1 = (r0 + PAR_ROWS).min(self.nrows);
                    let mut xp = vec![f.zero(); self.ncols * b];
                    spmm_t_rows(self, f, b, &y[r0 * b..r1 * b], r0..r1, &mut xp);
                    xp
                })
                .collect();
            for p in parts {
                for (xi, pi) in x.iter_mut().zip(p) {
                    *xi = f.add(*xi, pi);
                }
            }
            return Ok(());
        }
        let _ = par;
        spmm_t_rows(self, f, b, y, 0..self.nrows, x);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modp::field::{Mersenne61, P61, Sampler};

    fn rand_small(
        nrows: usize,
        ncols: usize,
        per_row: usize,
        seed: u64,
        cmax: i64,
    ) -> CsrMatrix<i64> {
        let s = Sampler::new(seed);
        let t = (0..nrows).flat_map(|i| {
            (0..per_row).map(move |k| {
                let c = (s.raw(1, i as u64, k as u64) % ncols as u64) as u32;
                let v = (s.raw(2, i as u64, k as u64) % (2 * cmax as u64 + 1)) as i64 - cmax;
                (i as u32, c, v)
            })
        });
        // duplicates keep the first value, so |c| <= cmax holds exactly
        CsrMatrix::from_triplets(nrows, ncols, t.collect::<Vec<_>>(), |a, _| a, |a| a == 0).unwrap()
    }

    fn dense_mul<F: PrimeField>(
        f: &F,
        a: &CsrMatrix<i64>,
        b: usize,
        x: &[F::Elem],
    ) -> Vec<F::Elem> {
        let d = a.to_dense(0);
        let mut y = vec![f.zero(); a.nrows * b];
        for i in 0..a.nrows {
            for j in 0..a.ncols {
                for k in 0..b {
                    y[i * b + k] = f.add(y[i * b + k], f.mul(f.from_i64(d[i][j]), x[j * b + k]));
                }
            }
        }
        y
    }

    fn check_field<F: PrimeField>(f: F)
    where
        F::Elem: ModpValue<F>,
    {
        let s = Sampler::new(9);
        for (b, cmax) in [(1usize, 1i64), (2, 3), (7, 1 << 15), (32, 100)] {
            let a = rand_small(37, 53, 9, b as u64, cmax);
            let x: Vec<F::Elem> = (0..53 * b).map(|i| s.elem(&f, 5, i as u64, 0)).collect();
            let want = dense_mul(&f, &a, b, &x);
            let af = a.to_field(&f);
            let a32: CsrMatrix<i32> = a.to_small().unwrap();
            // i16 holds |c| < 2^15 only; at the bound 2^15 the conversion is refused
            let a16: Option<CsrMatrix<i16>> = a.to_small().ok();
            assert_eq!(
                a16.is_none(),
                a.vals.iter().map(|v| v.abs()).max().unwrap_or(0) > i16::MAX as i64
            );
            for par in [false, true] {
                let mut y = vec![f.zero(); 37 * b];
                af.spmm(&f, b, &x, &mut y, par).unwrap();
                assert_eq!(y, want, "field b={b}");
                let mut y2 = vec![f.zero(); 37 * b];
                a32.spmm(&f, b, &x, &mut y2, par).unwrap();
                assert_eq!(y2, want, "i32 b={b}");
                if let Some(a16) = &a16 {
                    a16.spmm(&f, b, &x, &mut y2, par).unwrap();
                    assert_eq!(y2, want, "i16 b={b}");
                }
                // transpose against the stored transpose
                let yv: Vec<F::Elem> = (0..37 * b).map(|i| s.elem(&f, 6, i as u64, 0)).collect();
                let wt = dense_mul(&f, &a.transpose(), b, &yv);
                let mut xt = vec![f.zero(); 53 * b];
                af.spmm_t(&f, b, &yv, &mut xt, par).unwrap();
                assert_eq!(xt, wt);
                a32.spmm_t(&f, b, &yv, &mut xt, par).unwrap();
                assert_eq!(xt, wt);
            }
        }
        let a = rand_small(3, 4, 2, 1, 1).to_field(&f);
        let mut y = vec![f.zero(); 2];
        assert!(a.spmm(&f, 1, &[f.zero(); 4], &mut y, false).is_err());
    }

    #[test]
    fn spmm_against_dense() {
        check_field(Mersenne61);
        check_field(Mont64::new(P61).unwrap());
        check_field(Mont64::new(5).unwrap());
        check_field(Barrett31::new((1 << 31) - 1).unwrap());
        check_field(Barrett31::new(3).unwrap());
    }

    #[test]
    fn large_par_spmm_t() {
        // more rows than one parallel chunk: the chunked transpose equals the serial one
        let f = Mersenne61;
        let a = rand_small(5000, 300, 4, 3, 2);
        let a8: CsrMatrix<i8> = a.to_small().unwrap();
        let s = Sampler::new(1);
        let y: Vec<u64> = (0..5000 * 3).map(|i| s.elem(&f, 0, i, 0)).collect();
        let (mut x1, mut x2) = (vec![0u64; 900], vec![0u64; 900]);
        a8.spmm_t(&f, 3, &y, &mut x1, false).unwrap();
        a8.spmm_t(&f, 3, &y, &mut x2, true).unwrap();
        assert_eq!(x1, x2);
        assert_eq!(x1, dense_mul(&f, &a.transpose(), 3, &y));
    }

    #[test]
    fn to_field_sums_and_drops() {
        let a = CsrMatrix {
            nrows: 1,
            ncols: 3,
            indptr: vec![0, 3],
            indices: vec![2, 0, 2],
            vals: vec![2i64, 5, 3],
        };
        let f = Barrett31::new(5).unwrap();
        let m = a.to_field(&f);
        // column 0: 5 = 0 mod 5 dropped; column 2: 2 + 3 = 0 dropped
        assert_eq!(m.nnz(), 0);
        let g = Barrett31::new(7).unwrap();
        let m = a.to_field(&g);
        assert_eq!(m.indices, vec![0, 2]);
        assert_eq!(m.vals, vec![5, 5]);
        m.validate().unwrap();
    }
}
