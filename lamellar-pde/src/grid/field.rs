//! Views of a PE's block as a `D`-dimensional row-major array (no ghosts), and filling a block from a function of
//! the coordinates or of the decomposition-independent lexicographic index (seeded fields).

#![forbid(unsafe_code)]

use super::GridLayout;
use crate::error::PdeLocalError;
use lamellar_solvers::Scalar;

/// Row-major strides of extents `ext`.
pub(crate) fn strides<const D: usize>(ext: [usize; D]) -> [usize; D] {
    let mut s = [1usize; D];
    for d in (0..D.saturating_sub(1)).rev() {
        s[d] = s[d + 1] * ext[d + 1];
    }
    s
}

/// A read-only view of a block of extents `ext` (row-major, `cols` scalars per point).
#[derive(Clone, Copy, Debug)]
pub struct FieldView<'a, S, const D: usize> {
    data: &'a [S],
    ext: [usize; D],
    strides: [usize; D],
    cols: usize,
}

impl<'a, S: Scalar, const D: usize> FieldView<'a, S, D> {
    /// A view of `data` as extents `ext` with one scalar per point.
    pub fn new(data: &'a [S], ext: [usize; D]) -> Result<Self, PdeLocalError> {
        Self::with_cols(data, ext, 1)
    }
    /// A view with `cols` scalars per point (a row-major block of `cols` columns).
    pub fn with_cols(data: &'a [S], ext: [usize; D], cols: usize) -> Result<Self, PdeLocalError> {
        let n: usize = ext.iter().product::<usize>() * cols;
        if data.len() != n {
            return Err(PdeLocalError::Shape {
                what: "field",
                expected: n as u64,
                got: data.len() as u64,
            });
        }
        Ok(Self {
            data,
            ext,
            strides: strides(ext),
            cols,
        })
    }
    /// The extents.
    pub fn extent(&self) -> [usize; D] {
        self.ext
    }
    /// Scalars per point.
    pub fn cols(&self) -> usize {
        self.cols
    }
    /// The flat index of point `i`.
    #[inline]
    pub fn index(&self, i: [usize; D]) -> usize {
        let mut k = 0;
        for d in 0..D {
            k += i[d] * self.strides[d];
        }
        k
    }
    /// Column `c` at point `i`.
    #[inline]
    pub fn at(&self, i: [usize; D], c: usize) -> S {
        self.data[self.index(i) * self.cols + c]
    }
    /// The data.
    pub fn data(&self) -> &'a [S] {
        self.data
    }
}

/// A mutable view of a block (row-major, `cols` scalars per point).
#[derive(Debug)]
pub struct FieldViewMut<'a, S, const D: usize> {
    data: &'a mut [S],
    ext: [usize; D],
    strides: [usize; D],
    cols: usize,
}

impl<'a, S: Scalar, const D: usize> FieldViewMut<'a, S, D> {
    /// A view of `data` as extents `ext` with one scalar per point.
    pub fn new(data: &'a mut [S], ext: [usize; D]) -> Result<Self, PdeLocalError> {
        Self::with_cols(data, ext, 1)
    }
    /// A view with `cols` scalars per point.
    pub fn with_cols(
        data: &'a mut [S],
        ext: [usize; D],
        cols: usize,
    ) -> Result<Self, PdeLocalError> {
        let n: usize = ext.iter().product::<usize>() * cols;
        if data.len() != n {
            return Err(PdeLocalError::Shape {
                what: "field",
                expected: n as u64,
                got: data.len() as u64,
            });
        }
        Ok(Self {
            data,
            ext,
            strides: strides(ext),
            cols,
        })
    }
    /// The extents.
    pub fn extent(&self) -> [usize; D] {
        self.ext
    }
    /// The flat index of point `i`.
    #[inline]
    pub fn index(&self, i: [usize; D]) -> usize {
        let mut k = 0;
        for d in 0..D {
            k += i[d] * self.strides[d];
        }
        k
    }
    /// Set column `c` at point `i`.
    #[inline]
    pub fn set(&mut self, i: [usize; D], c: usize, v: S) {
        let k = self.index(i) * self.cols + c;
        self.data[k] = v;
    }
    /// The data.
    pub fn data_mut(&mut self) -> &mut [S] {
        self.data
    }
}

/// `out[k] = f(x_k)` at the coordinates of this PE's points (`out.len() == local_len`).
pub fn fill<S: Scalar, const D: usize>(
    layout: &GridLayout<D>,
    out: &mut [S],
    f: impl Fn([f64; D]) -> S,
) -> Result<(), PdeLocalError> {
    fill_indexed(layout, out, |_, x| f(x))
}

/// `out[k] = f(lex, x_k)` with `lex` the lexicographic index of point `k` (decomposition-independent: seeded
/// fields, for example `f(lex, x) = seed::normal(seed, stream, lex)`).
pub fn fill_indexed<S: Scalar, const D: usize>(
    layout: &GridLayout<D>,
    out: &mut [S],
    f: impl Fn(u64, [f64; D]) -> S,
) -> Result<(), PdeLocalError> {
    let n = lamellar_solvers::layout::DistOperator::local_len(layout);
    if out.len() != n {
        return Err(PdeLocalError::Shape {
            what: "field",
            expected: n as u64,
            got: out.len() as u64,
        });
    }
    let g = layout.grid();
    for (k, o) in out.iter_mut().enumerate() {
        let i = layout.local_to_grid(k);
        *o = f(layout.lex_index(i), g.point(i));
    }
    Ok(())
}

/// Call `f(i)` for every index `i` of the box `lo <= i < hi`, in row-major order.
///
/// Not inlined into its callers: each closure still gets its own copy with `f` inlined into the loop, and the stencil
/// interior no longer depends on how much else the calling crate instantiates (inlined into the interior kernel, the
/// same loop ran 2.3 times slower in one binary of the PDE-C4b study; one call per row is the cost).
#[inline(never)]
pub(crate) fn for_each_index<const D: usize>(
    lo: [usize; D],
    hi: [usize; D],
    mut f: impl FnMut([usize; D]),
) {
    if D == 0 || (0..D).any(|d| lo[d] >= hi[d]) {
        return;
    }
    let mut i = lo;
    loop {
        f(i);
        let mut d = D;
        loop {
            if d == 0 {
                return;
            }
            d -= 1;
            i[d] += 1;
            if i[d] < hi[d] {
                break;
            }
            i[d] = lo[d];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_major_iteration() {
        let mut v = Vec::new();
        for_each_index([0, 1], [2, 3], |i| v.push(i));
        assert_eq!(v, vec![[0, 1], [0, 2], [1, 1], [1, 2]]);
        let mut c = 0;
        for_each_index([0, 0, 0], [2, 0, 2], |_| c += 1);
        assert_eq!(c, 0);
        assert_eq!(strides([2, 3, 4]), [12, 4, 1]);
    }
}
