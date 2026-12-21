//! Exact elimination mod p: dense ([`DenseMat`], [`OwnDense`], [`rref`], [`kernel_basis`]), the reference
//! incremental echelon ([`incremental_echelon`]), structured elimination ([`structured_rank`]), and rank / kernel
//! certificates.
//!
//! Which route (design §5.1): structured elimination on one node while fill stays under `fill_limit` (it gives
//! pivots, hence a [`Certificate::RankLowerBound`]); block Wiedemann over the team when it does not; the incremental
//! echelon for oracles, for reproducing the reference kernel's pivots, and for kernels of moderate sparse matrices.
//!
//! Kernel bases come only from the dense RREF and the incremental-echelon routes in 0.1 (review M7): kernels through
//! structured elimination need a transformation log (pivot rows, dedup column relations, peel order) that is a 0.2
//! item.

#![forbid(unsafe_code)]

mod dense;
mod echelon;
mod structured;

pub use dense::{DenseMat, DenseRank, DenseRankOut, OwnDense, kernel_basis, rref};
pub use echelon::{EchelonOut, incremental_echelon};
pub use structured::{
    DenseReport, PivotRule, RoundReport, StructuredOpts, StructuredReport, structured_rank,
};

use super::cert::{Certificate, MatrixId, SparseVecModp, matrix_id};
use super::field::PrimeField;
use super::spmm::ModpValue;
use crate::sparse::CsrMatrix;
use std::fmt;

/// Errors of the elimination routines.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ElimError {
    /// A matrix too large for the index types or for a dense allocation.
    TooLarge,
    /// A vector or matrix of the wrong size.
    Shape {
        /// what
        what: &'static str,
        /// expected
        expected: u64,
        /// given
        got: u64,
    },
    /// Invalid options.
    InvalidOpts(&'static str),
    /// An internal invariant failed (a bug; reported instead of a panic).
    Internal(&'static str),
}

impl fmt::Display for ElimError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ElimError::TooLarge => write!(f, "matrix too large"),
            ElimError::Shape {
                what,
                expected,
                got,
            } => write!(f, "{what}: size {got}, expected {expected}"),
            ElimError::InvalidOpts(s) => write!(f, "invalid options: {s}"),
            ElimError::Internal(s) => write!(f, "internal error: {s}"),
        }
    }
}

impl std::error::Error for ElimError {}

/// The matrix identity of a value matrix: integers for small-integer values, canonical residues for field values.
pub(crate) fn value_id<F: PrimeField, V: ModpValue<F>>(a: &CsrMatrix<V>, f: &F) -> MatrixId {
    let m = CsrMatrix {
        nrows: a.nrows,
        ncols: a.ncols,
        indptr: a.indptr.clone(),
        indices: a.indices.clone(),
        vals: a.vals.iter().map(|&v| V::int_value(f, v)).collect(),
    };
    matrix_id(&m)
}

/// Rank mod p by the default route: structured elimination on the tall orientation (`A^T` if `A` has more columns
/// than rows; same rank) with the [`OwnDense`] finish.
pub fn rank<F: PrimeField, V: ModpValue<F>>(a: &CsrMatrix<V>, f: &F) -> Result<u64, ElimError> {
    let opts = StructuredOpts::default();
    let mut d = OwnDense::default();
    if a.ncols > a.nrows {
        Ok(structured_rank(&a.transpose(), f, &opts, &mut d)?.rank)
    } else {
        Ok(structured_rank(a, f, &opts, &mut d)?.rank)
    }
}

/// Rank with a lower-bound certificate: the pivots of structured elimination (a nonsingular `r x r` submatrix mod
/// p), as [`Certificate::RankLowerBound`]. `track_indices` is forced on. The certificate's [`MatrixId`] is that of
/// the integer matrix for small-integer values, and of the canonical-residue matrix for field values.
pub fn rank_certificate<F: PrimeField, V: ModpValue<F>>(
    a: &CsrMatrix<V>,
    f: &F,
    opts: &StructuredOpts,
) -> Result<(u64, Certificate), ElimError> {
    let mut o = opts.clone();
    o.track_indices = true;
    let rep = structured_rank(a, f, &o, &mut OwnDense::default())?;
    let mut piv = rep
        .pivots
        .ok_or(ElimError::Internal("pivots not tracked"))?;
    piv.sort_unstable();
    let rows = piv.iter().map(|&(r, _)| r as u64).collect();
    let mut cols: Vec<u64> = piv.iter().map(|&(_, c)| c as u64).collect();
    cols.sort_unstable();
    Ok((
        rep.rank,
        Certificate::RankLowerBound {
            id: value_id(a, f),
            p: f.modulus(),
            rows,
            cols,
        },
    ))
}

/// The routes that provide kernels in 0.1 (M7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum KernelRoute {
    /// Dense RREF of the whole matrix (small and medium matrices).
    DenseRref,
    /// Incremental echelon, then back substitution.
    IncrementalEchelon,
}

/// The result of [`kernel_certificate`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct KernelResult {
    /// the rank mod p
    pub rank: u64,
    /// the pivots: a [`Certificate::RankLowerBound`]
    pub rank_cert: Certificate,
    /// the kernel basis: a [`Certificate::KernelModp`]
    pub kernel_cert: Certificate,
}

/// Local. Rank, a rank lower-bound certificate (the pivots) and a kernel certificate mod p (`ncols - r` independent
/// vectors in RREF normalisation: 1 at their free coordinate, 0 at the other free coordinates; canonical residues).
/// Both routes give the same kernel basis (the RREF is unique), with the free coordinates the non-pivot columns of
/// the RREF.
pub fn kernel_certificate<F: PrimeField, V: ModpValue<F>>(
    a: &CsrMatrix<V>,
    f: &F,
    route: KernelRoute,
    par: bool,
) -> Result<KernelResult, ElimError> {
    let id = value_id(a, f);
    let p = f.modulus();
    let ncols = a.ncols;
    #[allow(clippy::type_complexity)]
    let (rank, prow, pcol, basis): (usize, Vec<u64>, Vec<usize>, Vec<Vec<F::Elem>>) = match route {
        KernelRoute::DenseRref => {
            let m = DenseMat::from_sparse(*f, a)?;
            let out = OwnDense { panel: 64, par }.rank(m.clone())?;
            let (r, piv) = rref(m, par)?;
            let basis = dense::kernel_from_rref(f, ncols, &piv, |k, j| r.get(k, j));
            let rows = out.pivots.iter().map(|&(r, _)| r as u64).collect();
            (out.rank, rows, piv, basis)
        }
        KernelRoute::IncrementalEchelon => {
            let (out, rows) = echelon::incremental_echelon_rows(a, f, |v| V::elem(f, v), true)?;
            let red = echelon::back_substitute(f, ncols, &out, &rows);
            // RREF: rows ordered by pivot column
            let mut ord: Vec<usize> = (0..out.rank).collect();
            ord.sort_by_key(|&k| out.pivot_cols[k]);
            let piv: Vec<usize> = ord.iter().map(|&k| out.pivot_cols[k] as usize).collect();
            let basis = dense::kernel_from_rref(f, ncols, &piv, |k, j| red[ord[k]][j]);
            let prow = out.pivot_rows.iter().map(|&r| r as u64).collect();
            (out.rank, prow, piv, basis)
        }
    };
    let mut is_piv = vec![false; ncols];
    for &c in &pcol {
        is_piv[c] = true;
    }
    let free: Vec<u64> = (0..ncols as u64).filter(|&j| !is_piv[j as usize]).collect();
    let vectors = basis
        .iter()
        .map(|v| {
            let (idx, vals) = v
                .iter()
                .enumerate()
                .filter(|(_, x)| !f.is_zero(**x))
                .map(|(j, &x)| (j as u64, f.to_canonical(x)))
                .unzip();
            SparseVecModp { idx, vals }
        })
        .collect();
    let mut rows = prow;
    rows.sort_unstable();
    let mut cols: Vec<u64> = pcol.iter().map(|&c| c as u64).collect();
    cols.sort_unstable();
    Ok(KernelResult {
        rank: rank as u64,
        rank_cert: Certificate::RankLowerBound { id, p, rows, cols },
        kernel_cert: Certificate::KernelModp {
            id,
            p,
            free,
            vectors,
        },
    })
}

#[cfg(test)]
pub(crate) mod tests;
