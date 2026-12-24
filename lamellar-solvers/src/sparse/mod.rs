//! Compressed sparse rows ([`CsrMatrix`]) over small integers, field elements or floating-point values;
//! [`CsrOperator`], a floating-point CSR operator for the linear solvers and eigensolvers; and (feature `lamellar`)
//! their row distribution over a team (`dist`).
//!
//! The module is compiled with every feature set and nothing here depends on `modp`, which uses it.

#![forbid(unsafe_code)]

#[cfg(feature = "lamellar")]
pub mod dist;
pub mod op;

pub use op::CsrOperator;

use std::fmt;
use std::ops::Range;

/// Errors of the sparse module.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SparseError {
    /// `indptr` has the wrong length, is not non-decreasing, or does not end at `nnz`.
    BadIndptr,
    /// A column index is out of range, or the columns of a row are not strictly increasing.
    BadIndex {
        /// the row
        row: usize,
    },
    /// A stored zero.
    StoredZero {
        /// the row
        row: usize,
    },
    /// `indices` and `vals` differ in length.
    LengthMismatch,
    /// A dimension does not fit the index types (rows or columns above 2^32).
    TooLarge,
    /// An entry does not fit the target type, or `|c| > 2^15` ([`CsrMatrix::to_small`]).
    ValueRange {
        /// the row
        row: usize,
    },
    /// A vector or block of the wrong length.
    Shape {
        /// what
        what: &'static str,
        /// expected length
        expected: usize,
        /// given length
        got: usize,
    },
}

impl fmt::Display for SparseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SparseError::BadIndptr => write!(f, "malformed indptr"),
            SparseError::BadIndex { row } => {
                write!(
                    f,
                    "row {row}: column out of range or not strictly increasing"
                )
            }
            SparseError::StoredZero { row } => write!(f, "row {row}: stored zero"),
            SparseError::LengthMismatch => write!(f, "indices and vals differ in length"),
            SparseError::TooLarge => write!(f, "dimension too large for u32 column indices"),
            SparseError::ValueRange { row } => write!(f, "row {row}: entry out of range"),
            SparseError::Shape {
                what,
                expected,
                got,
            } => write!(f, "{what}: length {got}, expected {expected}"),
        }
    }
}

impl std::error::Error for SparseError {}

/// A stored value of a sparse matrix: tells zero from nonzero for [`CsrMatrix::validate`].
pub trait SparseValue: Copy + Send + Sync + PartialEq + fmt::Debug + 'static {
    /// Is this the zero value (bit pattern 0 for field elements)?
    fn is_zero_value(&self) -> bool;
}

macro_rules! sparse_value {
    ($($t:ty),*) => {$(
        impl SparseValue for $t {
            #[inline]
            fn is_zero_value(&self) -> bool {
                *self == 0
            }
        }
    )*};
}
sparse_value!(i8, i16, i32, i64, u32, u64);

/// Floating-point values (the operators of `sparse::op` and the eigensolvers): `+0.0` and `-0.0` are zero; a NaN is
/// not (it is reported by the finiteness checks instead).
impl SparseValue for f64 {
    #[inline]
    fn is_zero_value(&self) -> bool {
        *self == 0.0
    }
}

/// Complex values: zero when both parts are.
impl SparseValue for crate::c64 {
    #[inline]
    fn is_zero_value(&self) -> bool {
        self.re == 0.0 && self.im == 0.0
    }
}

pub(crate) mod sealed {
    /// Seals [`super::SmallInt`].
    pub trait Sealed {}
}

/// Integer coefficients allowed in a small-integer matrix (sealed: `i8`, `i16`, `i32`, with `|c| <= 2^15` checked by
/// [`CsrMatrix::to_small`]).
pub trait SmallInt: SparseValue + sealed::Sealed {
    /// The value as `i32`.
    fn to_i32(self) -> i32;
    /// From `i64`, if it fits the type.
    fn from_i64(x: i64) -> Option<Self>;
}

macro_rules! small_int {
    ($($t:ty),*) => {$(
        impl sealed::Sealed for $t {}
        impl SmallInt for $t {
            #[inline(always)]
            fn to_i32(self) -> i32 {
                self as i32
            }
            fn from_i64(x: i64) -> Option<Self> {
                <$t>::try_from(x).ok()
            }
        }
    )*};
}
small_int!(i8, i16, i32);

/// The largest `|c|` a small-integer matrix may hold.
pub const SMALL_MAX: u32 = 1 << 15;

/// Compressed sparse rows. Columns sorted and unique within a row, no stored zeros (checked by
/// [`CsrMatrix::validate`]). `V` is the stored value: a small integer type for integer matrices, `i64` for general
/// integer input, or a field element. Row pointers are `u64`; column indices are `u32` within one matrix.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CsrMatrix<V> {
    /// rows
    pub nrows: usize,
    /// columns
    pub ncols: usize,
    /// `nrows + 1` row pointers
    pub indptr: Vec<u64>,
    /// column of each entry
    pub indices: Vec<u32>,
    /// value of each entry
    pub vals: Vec<V>,
}

impl<V> CsrMatrix<V> {
    /// Stored entries.
    pub fn nnz(&self) -> u64 {
        self.indices.len() as u64
    }

    /// The range of row `i` in `indices` / `vals`.
    #[inline]
    pub fn row_range(&self, i: usize) -> Range<usize> {
        self.indptr[i] as usize..self.indptr[i + 1] as usize
    }

    /// Row `i`: its columns and values.
    #[inline]
    pub fn row(&self, i: usize) -> (&[u32], &[V]) {
        let r = self.row_range(i);
        (&self.indices[r.clone()], &self.vals[r])
    }
}

impl<V: SparseValue> CsrMatrix<V> {
    /// The empty `nrows x ncols` matrix.
    pub fn zeros(nrows: usize, ncols: usize) -> Self {
        Self {
            nrows,
            ncols,
            indptr: vec![0; nrows + 1],
            indices: Vec::new(),
            vals: Vec::new(),
        }
    }

    /// Check the structure: `indptr`, sorted unique columns in range, no stored zeros, sizes within the index types.
    pub fn validate(&self) -> Result<(), SparseError> {
        if self.ncols > u32::MAX as usize || self.nrows > u32::MAX as usize {
            return Err(SparseError::TooLarge);
        }
        if self.indices.len() != self.vals.len() {
            return Err(SparseError::LengthMismatch);
        }
        if self.indptr.len() != self.nrows + 1
            || self.indptr[0] != 0
            || self.indptr[self.nrows] != self.indices.len() as u64
            || self.indptr.windows(2).any(|w| w[0] > w[1])
        {
            return Err(SparseError::BadIndptr);
        }
        for i in 0..self.nrows {
            let (c, v) = self.row(i);
            if c.windows(2).any(|w| w[0] >= w[1])
                || c.last().is_some_and(|&x| x as usize >= self.ncols)
            {
                return Err(SparseError::BadIndex { row: i });
            }
            if v.iter().any(|x| x.is_zero_value()) {
                return Err(SparseError::StoredZero { row: i });
            }
        }
        Ok(())
    }

    /// Rows `rows` as a matrix of their own (same columns).
    pub fn row_block(&self, rows: Range<usize>) -> Self {
        let (a, b) = (
            self.indptr[rows.start] as usize,
            self.indptr[rows.end] as usize,
        );
        Self {
            nrows: rows.end - rows.start,
            ncols: self.ncols,
            indptr: self.indptr[rows.start..=rows.end]
                .iter()
                .map(|&x| x - a as u64)
                .collect(),
            indices: self.indices[a..b].to_vec(),
            vals: self.vals[a..b].to_vec(),
        }
    }

    /// The transpose (columns sorted within each row).
    pub fn transpose(&self) -> Self {
        let mut cnt = vec![0u64; self.ncols + 1];
        for &c in &self.indices {
            cnt[c as usize + 1] += 1;
        }
        for j in 0..self.ncols {
            cnt[j + 1] += cnt[j];
        }
        let indptr = cnt.clone();
        let mut pos = cnt;
        let nnz = self.indices.len();
        let mut indices = vec![0u32; nnz];
        let mut vals: Vec<V> = Vec::with_capacity(nnz);
        if let Some(&v0) = self.vals.first() {
            vals.resize(nnz, v0);
        }
        for i in 0..self.nrows {
            let (c, v) = self.row(i);
            for (&c, &v) in c.iter().zip(v) {
                let p = &mut pos[c as usize];
                indices[*p as usize] = i as u32;
                vals[*p as usize] = v;
                *p += 1;
            }
        }
        Self {
            nrows: self.ncols,
            ncols: self.nrows,
            indptr,
            indices,
            vals,
        }
    }

    /// Build from `(row, col, value)` with duplicates summed by `add` and zeros dropped by `is_zero`. Entries out of
    /// range are refused.
    pub fn from_triplets(
        nrows: usize,
        ncols: usize,
        t: impl IntoIterator<Item = (u32, u32, V)>,
        add: impl Fn(V, V) -> V,
        is_zero: impl Fn(V) -> bool,
    ) -> Result<Self, SparseError> {
        if ncols > u32::MAX as usize || nrows > u32::MAX as usize {
            return Err(SparseError::TooLarge);
        }
        let mut e: Vec<(u32, u32, V)> = t.into_iter().collect();
        if let Some(&(r, _, _)) = e
            .iter()
            .find(|&&(r, c, _)| r as usize >= nrows || c as usize >= ncols)
        {
            return Err(SparseError::BadIndex { row: r as usize });
        }
        e.sort_by_key(|x| (x.0, x.1));
        let mut indptr = vec![0u64; nrows + 1];
        let mut indices = Vec::with_capacity(e.len());
        let mut vals = Vec::with_capacity(e.len());
        let mut rows = Vec::with_capacity(e.len());
        for (r, c, v) in e {
            if rows.last() == Some(&r) && indices.last() == Some(&c) {
                if let Some(l) = vals.last_mut() {
                    *l = add(*l, v);
                }
            } else {
                rows.push(r);
                indices.push(c);
                vals.push(v);
            }
        }
        let (mut ri, mut ci, mut vi) = (Vec::new(), Vec::new(), Vec::new());
        for k in 0..vals.len() {
            if !is_zero(vals[k]) {
                ri.push(rows[k]);
                ci.push(indices[k]);
                vi.push(vals[k]);
            }
        }
        for &r in &ri {
            indptr[r as usize + 1] += 1;
        }
        for i in 0..nrows {
            indptr[i + 1] += indptr[i];
        }
        Ok(Self {
            nrows,
            ncols,
            indptr,
            indices: ci,
            vals: vi,
        })
    }

    /// The dense row-major form (tests and small matrices).
    pub fn to_dense(&self, zero: V) -> Vec<Vec<V>> {
        let mut d = vec![vec![zero; self.ncols]; self.nrows];
        for (i, row) in d.iter_mut().enumerate() {
            let (c, v) = self.row(i);
            for (&c, &v) in c.iter().zip(v) {
                row[c as usize] = v;
            }
        }
        d
    }

    /// From dense rows (zeros dropped).
    pub fn from_dense(rows: &[Vec<V>], ncols: usize) -> Self {
        let mut m = Self::zeros(rows.len(), ncols);
        for (i, r) in rows.iter().enumerate() {
            for (j, &v) in r.iter().enumerate().take(ncols) {
                if !v.is_zero_value() {
                    m.indices.push(j as u32);
                    m.vals.push(v);
                }
            }
            m.indptr[i + 1] = m.indices.len() as u64;
        }
        m
    }
}

impl<S: SmallInt> CsrMatrix<S> {
    /// `max |c|` over stored entries (0 for an empty matrix); passed to `lazy_terms_small` by the kernels (M13).
    pub fn max_abs(&self) -> u32 {
        self.vals
            .iter()
            .map(|v| v.to_i32().unsigned_abs())
            .max()
            .unwrap_or(0)
    }
}

impl CsrMatrix<i64> {
    /// Narrow to a small-integer matrix. Err unless every entry has `|c| <= 2^15` *and* fits `S` (M13: the check is on
    /// `|c|`, not only on the type's range).
    pub fn to_small<S: SmallInt>(&self) -> Result<CsrMatrix<S>, SparseError> {
        let mut vals = Vec::with_capacity(self.vals.len());
        for i in 0..self.nrows {
            for &v in self.row(i).1 {
                let s = (v.unsigned_abs() <= SMALL_MAX as u64)
                    .then(|| S::from_i64(v))
                    .flatten()
                    .ok_or(SparseError::ValueRange { row: i })?;
                vals.push(s);
            }
        }
        Ok(CsrMatrix {
            nrows: self.nrows,
            ncols: self.ncols,
            indptr: self.indptr.clone(),
            indices: self.indices.clone(),
            vals,
        })
    }
}

impl<S: SmallInt> CsrMatrix<S> {
    /// Widen to `i64` entries.
    pub fn to_i64(&self) -> CsrMatrix<i64> {
        CsrMatrix {
            nrows: self.nrows,
            ncols: self.ncols,
            indptr: self.indptr.clone(),
            indices: self.indices.clone(),
            vals: self.vals.iter().map(|v| v.to_i32() as i64).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> CsrMatrix<i64> {
        CsrMatrix::from_triplets(
            3,
            4,
            [
                (0, 1, 2i64),
                (2, 3, -1),
                (0, 1, 3),
                (1, 0, 4),
                (1, 2, 1),
                (1, 2, -1),
            ],
            |a, b| a + b,
            |a| a == 0,
        )
        .unwrap()
    }

    #[test]
    fn triplets_and_validate() {
        let m = sample();
        m.validate().unwrap();
        assert_eq!(m.nnz(), 3);
        assert_eq!(m.row(0), (&[1u32][..], &[5i64][..]));
        assert_eq!(m.row(1), (&[0u32][..], &[4i64][..]));
        let mut bad = m.clone();
        bad.vals[0] = 0;
        assert_eq!(bad.validate(), Err(SparseError::StoredZero { row: 0 }));
        let mut bad = m.clone();
        bad.indices[2] = 9;
        assert_eq!(bad.validate(), Err(SparseError::BadIndex { row: 2 }));
        let mut bad = m.clone();
        bad.indptr[1] = 5;
        assert_eq!(bad.validate(), Err(SparseError::BadIndptr));
        let mut bad = m.clone();
        bad.vals.pop();
        assert_eq!(bad.validate(), Err(SparseError::LengthMismatch));
        let unsorted = CsrMatrix {
            nrows: 1,
            ncols: 3,
            indptr: vec![0, 2],
            indices: vec![2, 1],
            vals: vec![1i64, 1],
        };
        assert_eq!(unsorted.validate(), Err(SparseError::BadIndex { row: 0 }));
        assert!(CsrMatrix::from_triplets(2, 2, [(2, 0, 1i64)], |a, b| a + b, |a| a == 0).is_err());
    }

    #[test]
    fn transpose_round_trip() {
        let m = sample();
        let t = m.transpose();
        t.validate().unwrap();
        assert_eq!((t.nrows, t.ncols), (4, 3));
        assert_eq!(t.transpose(), m);
        let d = m.to_dense(0);
        let dt = t.to_dense(0);
        for i in 0..3 {
            for j in 0..4 {
                assert_eq!(d[i][j], dt[j][i]);
            }
        }
        assert_eq!(CsrMatrix::from_dense(&d, 4), m);
        let b = m.row_block(1..3);
        assert_eq!(b.nrows, 2);
        assert_eq!(b.row(0), m.row(1));
    }

    #[test]
    fn to_small_checks_abs() {
        let m = CsrMatrix::from_dense(&[vec![1i64, -(1 << 15)], vec![0, 300]], 2);
        assert!(m.to_small::<i32>().is_ok());
        assert_eq!(m.to_small::<i8>(), Err(SparseError::ValueRange { row: 0 }));
        let s: CsrMatrix<i32> = m.to_small().unwrap();
        assert_eq!(s.max_abs(), 1 << 15);
        // fits i32 but |c| > 2^15
        let big = CsrMatrix::from_dense(&[vec![(1i64 << 15) + 1]], 1);
        assert_eq!(
            big.to_small::<i32>(),
            Err(SparseError::ValueRange { row: 0 })
        );
        assert_eq!(s.to_i64(), m);
    }
}
