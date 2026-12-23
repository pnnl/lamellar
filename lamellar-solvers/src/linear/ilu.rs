//! [`BlockIlu0`]: an incomplete LU factorization with zero fill of each PE's diagonal block (block Jacobi over PEs,
//! ILU(0) within a block). No communication: the couplings to other PEs' rows are dropped, so the preconditioner
//! depends on the decomposition (like any block preconditioner) but is a fixed linear map for GMRES.
//!
//! The factorization is the row-wise (IKJ) ILU(0) on the sparsity of the block: `L` unit lower and `U` upper, both
//! on the pattern of `A`; `apply_inv` is one forward and one backward substitution in row order (no reduction,
//! deterministic). It is the smoother and preconditioner of the monotone (M-matrix) discretizations, where ILU(0)
//! exists without pivoting.

use super::LinearFailure;
use crate::error::SolverError;
use crate::layout::DistOperator;
use crate::linear::Preconditioner;
use crate::scalar::Scalar;
use crate::sparse::CsrMatrix;
use std::convert::Infallible;
use std::ops::Range;

/// ILU(0) of this PE's diagonal block: the couplings to other PEs' rows are dropped (block Jacobi over PEs, ILU(0)
/// within a block). No communication; a fixed linear map for GMRES.
#[derive(Clone, Debug)]
pub struct BlockIlu0<S> {
    n: u64,
    range: Range<u64>,
    /// `L` (strictly below the diagonal, unit diagonal implied) and `U` (from the diagonal) in the pattern of `A`
    lu: CsrMatrix<S>,
    /// the position of each row's diagonal entry in `lu`
    diag: Vec<usize>,
    /// `1 / u_ii`
    inv: Vec<S>,
}

impl<S: Scalar> BlockIlu0<S> {
    /// Factor `block`, this PE's rows of `op` (`op.local_len()` rows) with local column indices: `0 .. local_len`
    /// are this PE's own columns, and entries in higher columns (couplings to other PEs, ghost columns) are dropped.
    /// Columns must be sorted and unique within a row, and every row must hold its diagonal. Local (no
    /// communication): `InvalidInput` for a malformed block, or a zero or non-finite pivot on this PE (the caller
    /// agrees it, e.g. with [`agree_result`](crate::error::agree_result), before a collective solve).
    pub fn new<O: DistOperator + ?Sized>(
        op: &O,
        block: &CsrMatrix<S>,
    ) -> Result<Self, SolverError<Infallible, LinearFailure>> {
        let n = op.local_len();
        if block.nrows != n || block.indptr.len() != n + 1 {
            return Err(SolverError::InvalidInput(
                "BlockIlu0: the block's rows are not the operator's local rows",
            ));
        }
        if block.indices.len() != block.vals.len()
            || block.indptr.last().copied() != Some(block.indices.len() as u64)
            || block.indptr.windows(2).any(|w| w[0] > w[1])
        {
            return Err(SolverError::InvalidInput("BlockIlu0: malformed CSR"));
        }
        // keep the own columns
        let mut indptr = Vec::with_capacity(n + 1);
        let mut indices = Vec::new();
        let mut vals = Vec::new();
        let mut diag = Vec::with_capacity(n);
        indptr.push(0u64);
        for i in 0..n {
            let (cols, vs) = block.row(i);
            let mut last: Option<u32> = None;
            let mut d = None;
            for (&c, &v) in cols.iter().zip(vs) {
                if last.is_some_and(|l| c <= l) {
                    return Err(SolverError::InvalidInput(
                        "BlockIlu0: columns not sorted and unique within a row",
                    ));
                }
                last = Some(c);
                if (c as usize) < n {
                    if c as usize == i {
                        d = Some(indices.len());
                    }
                    indices.push(c);
                    vals.push(v);
                }
            }
            diag.push(d.ok_or(SolverError::InvalidInput(
                "BlockIlu0: a row without its diagonal entry",
            ))?);
            indptr.push(indices.len() as u64);
        }
        let mut lu = CsrMatrix {
            nrows: n,
            ncols: n,
            indptr,
            indices,
            vals,
        };
        // IKJ ILU(0): for each row i and each k < i in the row, l_ik = a_ik / u_kk, then a_ij -= l_ik u_kj for the
        // j > k of row k that are in row i's pattern
        let mut pos = vec![usize::MAX; n];
        let mut inv = vec![S::zero(); n];
        for i in 0..n {
            let r = lu.row_range(i);
            for e in r.clone() {
                pos[lu.indices[e] as usize] = e;
            }
            for e in r.start..diag[i] {
                let k = lu.indices[e] as usize;
                let l = lu.vals[e] * inv[k];
                lu.vals[e] = l;
                for f in diag[k] + 1..lu.row_range(k).end {
                    let p = pos[lu.indices[f] as usize];
                    if p != usize::MAX {
                        let u = lu.vals[f];
                        lu.vals[p] -= l * u;
                    }
                }
            }
            let p = lu.vals[diag[i]];
            if !(p.is_finite() && p.abs2() > 0.0) {
                return Err(SolverError::InvalidInput(
                    "BlockIlu0: a zero or non-finite pivot",
                ));
            }
            inv[i] = S::one() / p;
            for e in r {
                pos[lu.indices[e] as usize] = usize::MAX;
            }
        }
        Ok(Self {
            n: op.global_len(),
            range: op.local_range(),
            lu,
            diag,
            inv,
        })
    }

    /// The factors: `L` strictly below each row's diagonal entry (unit diagonal implied), `U` from it.
    pub fn factors(&self) -> &CsrMatrix<S> {
        &self.lu
    }
}

impl<S: Scalar> DistOperator for BlockIlu0<S> {
    fn global_len(&self) -> u64 {
        self.n
    }
    fn local_range(&self) -> Range<u64> {
        self.range.clone()
    }
}

impl<S: Scalar> Preconditioner<S> for BlockIlu0<S> {
    type Error = Infallible;
    /// `z = U^{-1} L^{-1} r` (lengths are the caller's responsibility, as for the operators).
    fn apply_inv(&mut self, r: &[S], z: &mut [S]) -> Result<(), Infallible> {
        let lu = &self.lu;
        let n = self.diag.len();
        for i in 0..n {
            let mut s = r[i];
            for e in lu.row_range(i).start..self.diag[i] {
                s -= lu.vals[e] * z[lu.indices[e] as usize];
            }
            z[i] = s;
        }
        for i in (0..n).rev() {
            let mut s = z[i];
            for e in self.diag[i] + 1..lu.row_range(i).end {
                s -= lu.vals[e] * z[lu.indices[e] as usize];
            }
            z[i] = s * self.inv[i];
        }
        Ok(())
    }
}
