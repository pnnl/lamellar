//! Dense matrices over `F_p` and our own dense elimination ([`OwnDense`], [`rref`], [`kernel_basis`]).

use super::ElimError;
use crate::modp::field::PrimeField;
use crate::modp::spmm::ModpValue;
use crate::sparse::CsrMatrix;

/// Dense matrix over `F`, row-major, owned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DenseMat<F: PrimeField> {
    f: F,
    rows: usize,
    cols: usize,
    data: Vec<F::Elem>,
}

/// The largest dense matrix the crate allocates (entries).
const DENSE_MAX_ENTRIES: u128 = 1 << 36;

impl<F: PrimeField> DenseMat<F> {
    /// The `rows x cols` zero matrix.
    pub fn zeros(f: F, rows: usize, cols: usize) -> Self {
        Self {
            f,
            rows,
            cols,
            data: vec![f.zero(); rows * cols],
        }
    }

    /// The dense form of a sparse matrix (values mapped into `F`). Err if it would exceed 2^36 entries.
    pub fn from_sparse<V: ModpValue<F>>(f: F, a: &CsrMatrix<V>) -> Result<Self, ElimError> {
        if a.nrows as u128 * a.ncols as u128 > DENSE_MAX_ENTRIES {
            return Err(ElimError::TooLarge);
        }
        let mut m = Self::zeros(f, a.nrows, a.ncols);
        for i in 0..a.nrows {
            let (c, v) = a.row(i);
            let r = m.row_mut(i);
            for (&c, &v) in c.iter().zip(v) {
                r[c as usize] = f.add(r[c as usize], V::elem(&f, v));
            }
        }
        Ok(m)
    }

    /// The dense form of a sparse matrix of field elements.
    pub(crate) fn from_elems(f: F, a: &CsrMatrix<F::Elem>) -> Result<Self, ElimError> {
        if a.nrows as u128 * a.ncols as u128 > DENSE_MAX_ENTRIES {
            return Err(ElimError::TooLarge);
        }
        let mut m = Self::zeros(f, a.nrows, a.ncols);
        for i in 0..a.nrows {
            let (c, v) = a.row(i);
            let r = m.row_mut(i);
            for (&c, &v) in c.iter().zip(v) {
                r[c as usize] = f.add(r[c as usize], v);
            }
        }
        Ok(m)
    }

    /// From canonical residues, row-major (tests and small inputs).
    pub fn from_canonical(f: F, rows: usize, cols: usize, vals: &[u64]) -> Result<Self, ElimError> {
        if vals.len() != rows * cols {
            return Err(ElimError::Shape {
                what: "dense values",
                expected: (rows * cols) as u64,
                got: vals.len() as u64,
            });
        }
        Ok(Self {
            f,
            rows,
            cols,
            data: vals.iter().map(|&v| f.from_u64(v)).collect(),
        })
    }

    /// The field.
    pub fn field(&self) -> &F {
        &self.f
    }

    /// Rows.
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// Columns.
    pub fn cols(&self) -> usize {
        self.cols
    }

    /// Row `i`.
    pub fn row(&self, i: usize) -> &[F::Elem] {
        &self.data[i * self.cols..(i + 1) * self.cols]
    }

    /// Row `i`, mutable.
    pub fn row_mut(&mut self, i: usize) -> &mut [F::Elem] {
        &mut self.data[i * self.cols..(i + 1) * self.cols]
    }

    /// Entry `(i, j)`.
    pub fn get(&self, i: usize, j: usize) -> F::Elem {
        self.data[i * self.cols + j]
    }

    /// Entries as canonical residues, row-major.
    pub fn to_canonical(&self) -> Vec<u64> {
        self.data.iter().map(|&v| self.f.to_canonical(v)).collect()
    }

    fn swap_rows(&mut self, a: usize, b: usize) {
        if a != b {
            for j in 0..self.cols {
                self.data.swap(a * self.cols + j, b * self.cols + j);
            }
        }
    }
}

/// Rank and pivots of a dense matrix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DenseRankOut {
    /// the rank
    pub rank: usize,
    /// pivot `(row, col)` pairs in the original indices of the dense matrix: an `r x r` nonsingular submatrix
    pub pivots: Vec<(u32, u32)>,
}

/// The dense step of structured elimination. [`OwnDense`] is the implementation in this crate; an application may
/// implement this with another library in its own repository (FLINT's `nmod_mat_rank` gives no pivots: use its
/// rref or lu).
pub trait DenseRank<F: PrimeField> {
    /// Rank and an `r x r` nonsingular submatrix (pivots).
    fn rank(&mut self, m: DenseMat<F>) -> Result<DenseRankOut, ElimError>;
}

/// Our dense elimination: right-looking elimination with row pivoting (rank-revealing; pivot columns are the
/// leftmost independent ones, pivot rows the first nonzero in the current order), rayon over rows below the pivot
/// with a fixed split.
#[derive(Clone, Debug)]
pub struct OwnDense {
    /// rows per parallel task in the update
    pub panel: usize,
    /// use rayon (feature `rayon`; never changes results). Off by default; enable inside `pool.install` (see `TsqrOpts::par`).
    pub par: bool,
}

impl Default for OwnDense {
    fn default() -> Self {
        Self {
            panel: 64,
            par: false,
        }
    }
}

/// `row[j] -= c * piv[j]` for `j >= from`.
#[inline]
fn axpy<F: PrimeField>(f: &F, row: &mut [F::Elem], piv: &[F::Elem], c: F::Elem, from: usize) {
    for (x, &p) in row[from..].iter_mut().zip(&piv[from..]) {
        if !f.is_zero(p) {
            *x = f.sub(*x, f.mul(c, p));
        }
    }
}

/// Eliminate below (and with `all`, also above) pivot row `r` at column `c` (pivot normalised to 1).
fn eliminate<F: PrimeField>(
    m: &mut DenseMat<F>,
    r: usize,
    c: usize,
    all: bool,
    panel: usize,
    par: bool,
) {
    let cols = m.cols;
    let f = m.f;
    let piv: Vec<F::Elem> = m.row(r).to_vec();
    let start = if all { 0 } else { r + 1 };
    let body = &mut m.data[start * cols..];
    let update = |rr: usize, row: &mut [F::Elem]| {
        if all && rr == r {
            return;
        }
        let a = row[c];
        if !f.is_zero(a) {
            axpy(&f, row, &piv, a, c);
        }
    };
    #[cfg(feature = "rayon")]
    if par {
        use rayon::prelude::*;
        body.par_chunks_mut(cols * panel.max(1))
            .enumerate()
            .for_each(|(k, chunk)| {
                for (t, row) in chunk.chunks_mut(cols).enumerate() {
                    update(start + k * panel.max(1) + t, row);
                }
            });
        return;
    }
    let _ = (par, panel);
    for (t, row) in body.chunks_mut(cols).enumerate() {
        update(start + t, row);
    }
}

/// Row-echelon (or with `reduced`, reduced row-echelon) form in place; returns the pivots `(original row, col)` in
/// column order.
fn echelon<F: PrimeField>(
    m: &mut DenseMat<F>,
    reduced: bool,
    panel: usize,
    par: bool,
) -> Vec<(u32, u32)> {
    let f = m.f;
    let mut perm: Vec<u32> = (0..m.rows as u32).collect();
    let mut pivots = Vec::new();
    let mut r = 0;
    for c in 0..m.cols {
        if r == m.rows {
            break;
        }
        let Some(p) = (r..m.rows).find(|&i| !f.is_zero(m.get(i, c))) else {
            continue;
        };
        m.swap_rows(p, r);
        perm.swap(p, r);
        // the pivot is nonzero, so the inverse exists
        let Some(inv) = f.inv(m.get(r, c)) else {
            continue;
        };
        for x in m.row_mut(r)[c..].iter_mut() {
            *x = f.mul(*x, inv);
        }
        eliminate(m, r, c, reduced, panel, par);
        pivots.push((perm[r], c as u32));
        r += 1;
    }
    pivots
}

impl<F: PrimeField> DenseRank<F> for OwnDense {
    fn rank(&mut self, mut m: DenseMat<F>) -> Result<DenseRankOut, ElimError> {
        let pivots = echelon(&mut m, false, self.panel, self.par);
        Ok(DenseRankOut {
            rank: pivots.len(),
            pivots,
        })
    }
}

/// Reduced row echelon form (unique for the matrix) and its pivot columns. The rows are permuted; the zero rows are
/// at the bottom.
pub fn rref<F: PrimeField>(
    mut m: DenseMat<F>,
    par: bool,
) -> Result<(DenseMat<F>, Vec<usize>), ElimError> {
    let piv = echelon(&mut m, true, 64, par);
    Ok((m, piv.iter().map(|&(_, c)| c as usize).collect()))
}

/// A kernel basis from the RREF, as canonical residues in `0..p`: one vector per free column `j`, with 1 at `j`, 0
/// at the other free columns, and `-R[k][j]` at pivot column `k`. Canonical: the RREF is unique, so this basis is
/// unique for a given matrix and column order. (A caller that feeds it back into field arithmetic converts with
/// [`PrimeField::from_canonical_slice`].)
pub fn kernel_basis<F: PrimeField>(m: DenseMat<F>, par: bool) -> Result<Vec<Vec<u64>>, ElimError> {
    let f = *m.field();
    let cols = m.cols();
    let (r, piv) = rref(m, par)?;
    Ok(kernel_from_rref(&f, cols, &piv, |k, j| r.get(k, j))
        .into_iter()
        .map(|v| {
            let mut c = vec![0u64; v.len()];
            f.to_canonical_slice(&v, &mut c);
            c
        })
        .collect())
}

/// Kernel vectors from a reduced echelon form given by `entry(k, j)` (row `k` has its leading 1 at `piv[k]`).
pub(crate) fn kernel_from_rref<F: PrimeField>(
    f: &F,
    cols: usize,
    piv: &[usize],
    entry: impl Fn(usize, usize) -> F::Elem,
) -> Vec<Vec<F::Elem>> {
    let mut is_piv = vec![false; cols];
    for &c in piv {
        is_piv[c] = true;
    }
    (0..cols)
        .filter(|&j| !is_piv[j])
        .map(|j| {
            let mut v = vec![f.zero(); cols];
            v[j] = f.one();
            for (k, &pc) in piv.iter().enumerate() {
                v[pc] = f.neg(entry(k, j));
            }
            v
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modp::field::{Barrett31, Mersenne61, Mont64, Sampler};

    fn rand_mat<F: PrimeField>(f: F, r: usize, c: usize, rank: usize, seed: u64) -> DenseMat<F> {
        // product of r x rank and rank x c random matrices
        let s = Sampler::new(seed);
        let mut m = DenseMat::zeros(f, r, c);
        for i in 0..r {
            for j in 0..c {
                let mut a = f.zero();
                for k in 0..rank {
                    a = f.add(
                        a,
                        f.mul(
                            s.elem(&f, 1, i as u64, k as u64),
                            s.elem(&f, 2, k as u64, j as u64),
                        ),
                    );
                }
                m.row_mut(i)[j] = a;
            }
        }
        m
    }

    #[test]
    fn dense_rank_and_pivots() {
        for (r, c, k) in [
            (10usize, 12usize, 4usize),
            (12, 10, 10),
            (5, 5, 0),
            (30, 20, 13),
        ] {
            let m = rand_mat(Mersenne61, r, c, k, (r * c + k) as u64);
            for par in [false, true] {
                let out = OwnDense { panel: 3, par }.rank(m.clone()).unwrap();
                assert_eq!(out.rank, k);
                // the pivot submatrix is nonsingular
                let mut sub = DenseMat::zeros(Mersenne61, k, k);
                for (a, &(pr, _)) in out.pivots.iter().enumerate() {
                    for (b, &(_, pc)) in out.pivots.iter().enumerate() {
                        sub.row_mut(a)[b] = m.get(pr as usize, pc as usize);
                    }
                }
                assert_eq!(OwnDense::default().rank(sub).unwrap().rank, k);
            }
        }
    }

    #[test]
    fn rref_unique_and_kernel() {
        let f = Barrett31::new(101).unwrap();
        let m = rand_mat(f, 8, 11, 5, 3);
        // permuted rows give the same RREF
        let mut p = m.clone();
        p.swap_rows(0, 7);
        p.swap_rows(2, 5);
        let (r1, c1) = rref(m.clone(), false).unwrap();
        let (r2, c2) = rref(p, true).unwrap();
        assert_eq!(r1, r2);
        assert_eq!(c1, c2);
        let ker = kernel_basis(m.clone(), false).unwrap();
        assert_eq!(ker.len(), 11 - 5);
        for v in &ker {
            for i in 0..8 {
                let mut s = f.zero();
                for (j, &vj) in v.iter().enumerate().take(11) {
                    s = f.add(s, f.mul(m.get(i, j), f.from_u64(vj)));
                }
                assert_eq!(s, 0);
            }
        }
    }

    #[test]
    fn kernel_basis_is_canonical_for_montgomery_form() {
        // Mont64's internal form differs from the residue: the basis must be canonical (below p, the same
        // residues as a canonical-form field over the same prime would give).
        let p = 1_000_003;
        let (fm, fb) = (Mont64::new(p).unwrap(), Barrett31::new(p).unwrap());
        let vals: Vec<u64> = (0..6 * 9).map(|i| (i * i * 7 + 3) % 5).collect();
        let km = kernel_basis(DenseMat::from_canonical(fm, 6, 9, &vals).unwrap(), false).unwrap();
        let kb = kernel_basis(DenseMat::from_canonical(fb, 6, 9, &vals).unwrap(), false).unwrap();
        assert!(!km.is_empty());
        assert_eq!(km, kb);
        assert!(km.iter().flatten().all(|&x| x < p));
        let mut e = vec![0u64; 9];
        fm.from_canonical_slice(&km[0], &mut e);
        let mut back = vec![0u64; 9];
        fm.to_canonical_slice(&e, &mut back);
        assert_eq!(back, km[0]);
    }
}
