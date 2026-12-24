//! Distributed tall-skinny QR (TSQR) and SVD of a matrix distributed by contiguous rows, generic over the
//! [`Scalar`] `f64` / [`c64`](crate::c64).
//!
//! # Algorithm
//!
//! - **Leaves.** Each PE splits its rows into leaves of `chunk_rows` rows (the last one shorter; a PE with no rows has
//!   one empty leaf whose R is the `n x n` zero matrix) and factors each leaf by Householder QR, sequentially inside
//!   a leaf; with `par` the leaves run on the caller's rayon pool. `chunk_rows` depends on `n` only, never on the
//!   thread count.
//! - **Tree.** The leaf R factors (`n x n`, zero rows padded) are merged by a **binary tree in a canonical order**:
//!   inside each PE over its leaves, then over the PE roots in PE order. At every level nodes `(0, 1), (2, 3), ...` are
//!   merged with the lower-numbered one on top; an odd last node is carried up unchanged. Two full nodes merge by the
//!   structured triangle merge; a node with fewer than `n` rows below it (a short leaf or PE, or an empty PE) merges by
//!   a dense QR of the real rows only, so the padding rows never enter a reflector (the thin Q of a rank-deficient
//!   matrix stays orthonormal).
//! - **Transport.** The PE roots are all-gathered through [`Comm::allreduce_sum`] of a zero-padded buffer of
//!   `P (n (n + 1) / 2` scalars + 1 word) (every slot has one nonzero contribution, so the sum is exact in any order;
//!   the extra word is the PE's row count `min(rows, n)`), and
//!   **every PE merges the PE-level tree from the gathered buffer only**, its own slot included. `R` is therefore
//!   bitwise identical on every PE, and so are the singular values and `V` of [`tall_svd`], which every PE computes
//!   from `R` itself.
//! - **Q.** Implicit: the leaf reflectors (in the consumed block), the local tree and this PE's path of the PE-level
//!   tree. [`TsqrFactors::form_q`], [`TsqrFactors::apply_q`] are local; [`TsqrFactors::apply_qh`] needs one
//!   all-reduce of `n k` scalars.
//!
//! # Cost and envelope (transport A)
//!
//! The gather moves `P n (n + 1) / 2` scalars per PE, and every PE runs all `P - 1` PE-level merges (`O(P n^3)` flops
//! per PE, about `(2/3) n^3` real or `(8/3) n^3` complex each). Comfortable: `n <= 64` at `P <= 512`, `n <= 128` at
//! `P <= 256`. Beyond [`TsqrOpts::gather_max_words`] (default `2^24` f64 words, 128 MiB per PE) the entry points return
//! `Unsupported` on every PE before any exchange; `n = 256` complex is beyond it from `P = 256`.
//!
//! # Determinism
//!
//! Tier 1: bitwise identical for a fixed PE count, row split and `chunk_rows`, whatever the thread count, `par`, run
//! or backend. Tier 2: across PE counts and row splits the results agree to the backward-error bounds (they are
//! independent of `P` for `P <= m / n`).
//!
//! # Accuracy and limits
//!
//! - Backward error and loss of orthogonality are at LAPACK level for `P <= m / n`. In the short-PE regime
//!   (`P > m / n`, many PEs with fewer than `n` rows) they are about twice LAPACK's on small matrices: still a few
//!   `u`, far inside the `sqrt(m n) u` bounds.
//! - **Wide input** (`m < n` globally; TSQR is meant for `m >= n`): every output is **economy-sized** with
//!   `p = min(m, n)` (LAPACK, numpy `mode='reduced'` / `full_matrices=False`), the same on every PE:
//!   - `R` is `p x n`, upper trapezoidal, and `R^H R = A^H A`;
//!   - the explicit `Q` ([`TsqrFactors::form_q`], [`tsqr_inplace`], whose `a.cols()` becomes `p`) is
//!     `local_rows x p` with orthonormal columns, and `A = Q R`; [`TsqrFactors::apply_q`] takes a `p x k` matrix and
//!     [`TsqrFactors::apply_qh`] returns one ([`TsqrFactors::q_cols`] is `p`);
//!   - [`tall_svd`] gives `p` singular values, `U` `local_rows x p` and `V` `n x p`, with
//!     `A = U diag(sigma) V^H`. [`TallSvd::null_space`] still spans the whole null space (`n - rank` columns): it is
//!     completed with the orthogonal complement of `V` (`n - p` columns), kept inside the result.
//!
//!   For `m >= n`, `p = n` and nothing is trimmed.
//!
//! # Usage notes
//!
//! - [`TsqrOpts::par`] is **off by default**. When on, the leaves (and [`TsqrFactors::form_q`] /
//!   [`TsqrFactors::apply_q`] / [`tsqr_inplace`]'s Q, and `tall_svd`'s U) run on the **caller's current rayon
//!   pool**: turn it on inside `pool.install` with a pool sized for this PE. Outside `pool.install` the current pool
//!   is the global one, with one thread per core of the node, so with several PEs per node (e.g. 16 PEs x 4
//!   Lamellar threads on 64 cores) every PE would start all-core pools and oversubscribe the node. Results do not
//!   depend on it.
//! - With the Lamellar backend, drop the `TeamComm` and every team handle (`Arc<LamellarTeam>`) **before** the
//!   world: a team handle still alive past `drop(world)` makes the program hang at exit. (TSQR's factors and
//!   matrices hold no team.)

#![forbid(unsafe_code)]

mod tree;

use crate::comm::{Comm, CommError, check_agreement};
use crate::dense::householder::{geqr2, leaf_apply_q, leaf_apply_qh, leaf_r};
use crate::dense::{DenseError, Mat, MatMut, MatRef, SvdOpts, svd};
use crate::error::{SolverError, agree};
use crate::layout::{DistOperator, Partition, agree_entry};
use crate::outcome::Outcome;
use crate::scalar::Scalar;
use std::convert::Infallible;
use std::fmt;
use std::ops::Range;
use std::time::Instant;
use tree::Tree;

#[cfg(feature = "rayon")]
use rayon::prelude::*;

/// The failures of the TSQR family.
#[derive(Debug)]
#[non_exhaustive]
pub enum TsqrFailure {
    /// A NaN or infinite value in the input or in R.
    NonFinite {
        /// where
        what: &'static str,
    },
    /// A local dense kernel failed (on every PE alike: its input is replicated).
    Dense(DenseError),
}

impl fmt::Display for TsqrFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TsqrFailure::NonFinite { what } => write!(f, "tsqr: non-finite value in the {what}"),
            TsqrFailure::Dense(e) => write!(f, "tsqr: {e}"),
        }
    }
}

impl std::error::Error for TsqrFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            TsqrFailure::Dense(e) => Some(e),
            _ => None,
        }
    }
}

/// Errors of the TSQR entry points.
pub type TsqrError = SolverError<Infallible, TsqrFailure>;

fn dense_err(e: DenseError) -> TsqrError {
    SolverError::Method(TsqrFailure::Dense(e))
}

/// A local dense error as `Method(TsqrFailure::Dense)`, so `?` works on the dense kernels and the constructors in
/// code returning [`TsqrError`]. (`From<LayoutError>` and `From<CommError>` come with [`SolverError`].)
impl From<DenseError> for TsqrError {
    fn from(e: DenseError) -> Self {
        dense_err(e)
    }
}

/// The local row count of a block of `len` scalars in `cols` columns, checked locally and agreed (collective).
fn agreed_local_rows<C: Comm + ?Sized>(
    comm: &mut C,
    cols: usize,
    len: usize,
) -> Result<u64, TsqrError> {
    let local = if cols == 0 {
        Err(SolverError::InvalidInput(
            "from_local_rows: cols must be at least 1",
        ))
    } else if !len.is_multiple_of(cols) {
        Err(SolverError::Shape {
            what: "local block length (a multiple of cols)",
            expected: (len - len % cols) as u64,
            got: len as u64,
        })
    } else {
        Ok((len / cols) as u64)
    };
    agree(comm, local, false)
}

/// Options of the TSQR entry points.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct TsqrOpts {
    /// Rows per leaf. 0 (default) = auto: `max(4 n, 2048)` rounded up to a multiple of 64. Part of the tier-1
    /// configuration (recorded in [`TsqrCounts::chunk_rows`]).
    pub chunk_rows: usize,
    /// Run the leaf work on the caller's current rayon pool (default **false**). Turn it on inside `pool.install`
    /// with a pool sized for this PE: outside it the current pool is the global, all-core one, and with several PEs
    /// per node (e.g. 16 PEs x 4 Lamellar threads on 64 cores) the node is oversubscribed (see the module's usage
    /// notes). The factors keep the setting for [`TsqrFactors::form_q`] and [`TsqrFactors::apply_q`]. Does not
    /// change results (tier 1).
    pub par: bool,
    /// The largest all-gather, in f64 words per PE, before `Unsupported` (default `2^24`).
    pub gather_max_words: usize,
}

impl Default for TsqrOpts {
    fn default() -> Self {
        Self {
            chunk_rows: 0,
            par: false,
            gather_max_words: 1 << 24,
        }
    }
}

impl TsqrOpts {
    /// The defaults.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    /// Set `chunk_rows`.
    #[must_use]
    pub fn with_chunk_rows(mut self, v: usize) -> Self {
        self.chunk_rows = v;
        self
    }
    /// Set `par`.
    #[must_use]
    pub fn with_par(mut self, v: bool) -> Self {
        self.par = v;
        self
    }
    /// Set `gather_max_words`.
    #[must_use]
    pub fn with_gather_max_words(mut self, v: usize) -> Self {
        self.gather_max_words = v;
        self
    }
    /// `chunk_rows` 0 (auto) or in `1..=2^31`, `gather_max_words >= 1`. The `P n (n + 1) / 2` limit is checked by the
    /// entry points (`Unsupported`).
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.chunk_rows > 1 << 31 {
            return Err("TsqrOpts: chunk_rows above 2^31");
        }
        if self.gather_max_words == 0 {
            return Err("TsqrOpts: gather_max_words must be at least 1");
        }
        Ok(())
    }
    /// The leaf size used for `n` columns.
    pub fn chunk_rows_for(&self, n: usize) -> usize {
        if self.chunk_rows > 0 {
            self.chunk_rows
        } else {
            (4 * n).max(2048).div_ceil(64) * 64
        }
    }
}

/// Deterministic counters of a TSQR (identical on every PE except the per-PE leaf counts; tier 1).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TsqrCounts {
    /// PEs.
    pub pes: u64,
    /// Rows per leaf.
    pub chunk_rows: u64,
    /// Leaves on this PE.
    pub leaves_local: u64,
    /// Merges of this PE's leaf tree.
    pub merges_local: u64,
    /// Merges of the PE-level tree (run on every PE).
    pub merges_tree: u64,
    /// f64 words of the all-gather.
    pub gathered_words: u64,
    /// Jacobi sweeps of the small SVD ([`tall_svd`]; 0 otherwise).
    pub svd_sweeps: u64,
}

impl TsqrCounts {
    /// Field-by-field equality.
    pub fn bitwise_eq(&self, other: &Self) -> bool {
        self == other
    }
}

/// Seconds on this PE (informational).
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct TsqrTimings {
    /// Leaf factorizations.
    pub leaves: f64,
    /// The local leaf tree.
    pub local_tree: f64,
    /// The all-gather (and the entry agreements).
    pub gather: f64,
    /// The PE-level tree.
    pub tree: f64,
    /// The small SVD.
    pub svd: f64,
    /// Forming Q or U.
    pub form_q: f64,
}

/// Statistics of a TSQR entry point.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct TsqrStats {
    /// Deterministic counters.
    pub counts: TsqrCounts,
    /// This PE's seconds.
    pub timings: TsqrTimings,
}

// ------------------------------------------------------------------------------------------------ matrices

/// A tall matrix distributed by contiguous rows: this PE holds rows `range` (global indices) of a `global_rows x
/// cols` matrix, row-major. Over the PEs the ranges form a partition of `0..global_rows` in rank order (checked by
/// the collective entry points).
#[derive(Clone, Debug)]
pub struct DistTallMat<S> {
    global_rows: u64,
    cols: usize,
    range: Range<u64>,
    data: Vec<S>,
}

fn check_local(
    global_rows: u64,
    range: &Range<u64>,
    cols: usize,
    len: usize,
) -> Result<(), DenseError> {
    if range.start > range.end || range.end > global_rows {
        return Err(DenseError::InvalidInput(
            "rows: the range must lie inside 0..global_rows",
        ));
    }
    let need = (range.end - range.start) as usize * cols;
    if len != need {
        return Err(DenseError::Shape {
            what: "local block",
            expected: need as u64,
            got: len as u64,
        });
    }
    Ok(())
}

impl<S: Scalar> DistTallMat<S> {
    /// **Collective.** From each PE's own rows (`data.len() / cols` of them, in PE order): the global row count and
    /// this PE's range come from one all-reduce of the counts ([`Partition::from_local_rows`]). A length that is not
    /// a multiple of `cols`, or `cols = 0`, is an agreed error (that PE `Shape` / `InvalidInput`, the others
    /// `Remote`). The column count itself is agreed by the entry points.
    pub fn from_local_rows<C: Comm + ?Sized>(
        comm: &mut C,
        cols: usize,
        data: Vec<S>,
    ) -> Result<Self, TsqrError> {
        let rows = agreed_local_rows(comm, cols, data.len())?;
        let part = Partition::from_local_rows(comm, rows)?;
        let range = part.range(comm.rank());
        Ok(Self::from_local(part.n(), range, cols, data)?)
    }

    /// This PE's block (`data.len() == range.len() * cols`). Local; the layout is checked collectively by the entry
    /// points.
    pub fn from_local(
        global_rows: u64,
        range: Range<u64>,
        cols: usize,
        data: Vec<S>,
    ) -> Result<Self, DenseError> {
        check_local(global_rows, &range, cols, data.len())?;
        Ok(Self {
            global_rows,
            cols,
            range,
            data,
        })
    }
    /// This PE's block (`local_rows x cols`, contiguous row-major) as a matrix view; `.as_slice()` gives the flat
    /// data.
    pub fn local(&self) -> MatRef<'_, S> {
        MatRef::raw(self.local_rows(), self.cols, &self.data)
    }
    /// This PE's block (`local_rows x cols`), mutable. For the raw row-major data (element `(i, j)` of the block,
    /// global row `rows().start + i`, at `i * cols + j`) use [`MatMut::as_mut_slice`]. The shape cannot change
    /// through the view.
    pub fn local_mut(&mut self) -> MatMut<'_, S> {
        MatMut::raw(self.local_rows(), self.cols, &mut self.data)
    }
    /// Columns.
    pub fn cols(&self) -> usize {
        self.cols
    }
    /// Global rows.
    pub fn global_rows(&self) -> u64 {
        self.global_rows
    }
    /// This PE's rows.
    pub fn rows(&self) -> Range<u64> {
        self.range.clone()
    }
    /// Rows on this PE.
    pub fn local_rows(&self) -> usize {
        (self.range.end - self.range.start) as usize
    }
    /// The block, by value.
    pub fn into_local(self) -> Vec<S> {
        self.data
    }
    /// The block as an owned `local_rows x cols` matrix (no copy: the storage moves into the [`Mat`]).
    pub fn into_mat(self) -> Mat<S> {
        // the block length is local_rows * cols by construction (checked by every constructor)
        Mat::raw(self.local_rows(), self.cols, self.data)
    }
    /// A borrowed view.
    pub fn as_tall_ref(&self) -> TallRef<'_, S> {
        TallRef {
            global_rows: self.global_rows,
            cols: self.cols,
            range: self.range.clone(),
            data: &self.data,
        }
    }
}

impl<S> DistOperator for DistTallMat<S> {
    fn global_len(&self) -> u64 {
        self.global_rows
    }
    fn local_range(&self) -> Range<u64> {
        self.range.clone()
    }
}

/// A borrowed tall matrix (for example a block method's `local_len x b` row-major block).
#[derive(Clone, Debug)]
pub struct TallRef<'a, S> {
    global_rows: u64,
    cols: usize,
    range: Range<u64>,
    data: &'a [S],
}

impl<'a, S: Scalar> TallRef<'a, S> {
    /// **Collective.** As [`DistTallMat::from_local_rows`], borrowed.
    pub fn from_local_rows<C: Comm + ?Sized>(
        comm: &mut C,
        cols: usize,
        data: &'a [S],
    ) -> Result<Self, TsqrError> {
        let rows = agreed_local_rows(comm, cols, data.len())?;
        let part = Partition::from_local_rows(comm, rows)?;
        let range = part.range(comm.rank());
        Ok(Self::new(part.n(), range, cols, data)?)
    }

    /// As [`DistTallMat::from_local`], borrowed.
    pub fn new(
        global_rows: u64,
        range: Range<u64>,
        cols: usize,
        data: &'a [S],
    ) -> Result<Self, DenseError> {
        check_local(global_rows, &range, cols, data.len())?;
        Ok(Self {
            global_rows,
            cols,
            range,
            data,
        })
    }
}

impl<S> DistOperator for TallRef<'_, S> {
    fn global_len(&self) -> u64 {
        self.global_rows
    }
    fn local_range(&self) -> Range<u64> {
        self.range.clone()
    }
}

// ------------------------------------------------------------------------------------------------ factors

/// The TSQR of a [`DistTallMat`]: `R` (replicated) and the implicit `Q` of this PE's rows.
#[derive(Clone, Debug)]
pub struct TsqrFactors<S> {
    n: usize,
    global_rows: u64,
    range: Range<u64>,
    chunk: usize,
    /// `min(global_rows, n)`: the columns of `Q` and the rows of `R`
    p: usize,
    /// `TsqrOpts::par` of the factorization (used by `form_q` / `apply_q`; results do not depend on it)
    par: bool,
    /// the factored block (reflector vectors below the diagonals of the leaves)
    data: Vec<S>,
    leaf_taus: Vec<Vec<S>>,
    local_tree: Tree<S>,
    /// this PE's `n x n` block of the PE-level tree's Q
    x_pe: Vec<S>,
    r: Mat<S>,
}

impl<S: Scalar> TsqrFactors<S> {
    /// This PE's global rows (the range of the factored block).
    pub fn rows(&self) -> Range<u64> {
        self.range.clone()
    }

    /// `R` (`p x n` with `p = min(m, n)`: `n x n` upper triangular for `m >= n`, upper trapezoidal for wide input;
    /// real diagonal of either sign), bitwise identical on every PE.
    pub fn r(&self) -> &Mat<S> {
        &self.r
    }
    /// Columns `n` of `A`.
    pub fn cols(&self) -> usize {
        self.n
    }
    /// Columns of `Q` (and rows of `R`): `p = min(m, n)`, which is `n` unless the input is wide.
    pub fn q_cols(&self) -> usize {
        self.p
    }
    /// Rows on this PE.
    pub fn local_rows(&self) -> usize {
        (self.range.end - self.range.start) as usize
    }

    fn leaf_rows(&self, l: usize) -> usize {
        let lr = self.local_rows();
        (lr - (l * self.chunk).min(lr)).min(self.chunk)
    }

    /// `out (local_rows x kk) = this PE's rows of Q C`, for the replicated `n x kk` matrix `c` (row-major).
    fn apply_q_raw(&self, c: &[S], kk: usize, out: &mut [S], par: bool) {
        let n = self.n;
        // the root matrix of this PE's leaf tree: X_pe C
        let mut root = vec![S::zero(); n * kk];
        for i in 0..n {
            for l in 0..n {
                let x = self.x_pe[i * n + l];
                for j in 0..kk {
                    root[i * kk + j] += x * c[l * kk + j];
                }
            }
        }
        let ys = self.local_tree.down_all(root, n, kk);
        if self.local_rows() == 0 {
            return;
        }
        let chunk = self.chunk;
        let work = |(l, blk): (usize, &mut [S])| {
            let k = self.leaf_rows(l);
            let v = &self.data[l * chunk * n..(l * chunk + k) * n];
            leaf_apply_q(v, &self.leaf_taus[l], k, n, &ys[l], kk, blk);
        };
        for_each_chunk(out, chunk * kk, par, work);
    }

    /// This PE's rows of the explicit thin `Q` (`local_rows x p`, `p = min(m, n)`). Local.
    pub fn form_q(&self) -> Result<DistTallMat<S>, TsqrError> {
        let mut out = vec![S::zero(); self.local_rows() * self.p];
        self.form_q_into(&mut out)?;
        DistTallMat::from_local(self.global_rows, self.range.clone(), self.p, out)
            .map_err(dense_err)
    }

    /// [`Self::form_q`] into a caller buffer of `local_rows * p` scalars (`p` = [`Self::q_cols`]). Local.
    pub fn form_q_into(&self, out: &mut [S]) -> Result<(), TsqrError> {
        let (n, p) = (self.n, self.p);
        if out.len() != self.local_rows() * p {
            return Err(SolverError::Shape {
                what: "q block",
                expected: (self.local_rows() * p) as u64,
                got: out.len() as u64,
            });
        }
        let id = Mat::<S>::identity(n);
        if p == n {
            self.apply_q_raw(id.as_slice(), n, out, self.par);
        } else {
            // wide input (small by definition): the n-column Q, whose columns from p on are zero, then its first p
            let mut full = vec![S::zero(); self.local_rows() * n];
            self.apply_q_raw(id.as_slice(), n, &mut full, self.par);
            copy_cols(&full, n, p, out);
        }
        Ok(())
    }

    /// This PE's rows of `Q C` (`local_rows x kk`) for a replicated `p x kk` matrix `c` (`p` = [`Self::q_cols`]).
    /// Local.
    pub fn apply_q(&self, c: MatRef<'_, S>, out: &mut [S]) -> Result<(), TsqrError> {
        if c.rows() != self.p {
            return Err(SolverError::Shape {
                what: "c rows",
                expected: self.p as u64,
                got: c.rows() as u64,
            });
        }
        let kk = c.cols();
        if out.len() != self.local_rows() * kk {
            return Err(SolverError::Shape {
                what: "apply_q output",
                expected: (self.local_rows() * kk) as u64,
                got: out.len() as u64,
            });
        }
        if self.p < self.n {
            // wide input: C padded with zero rows to n x kk (Q's columns from p on are zero)
            let mut cp = vec![S::zero(); self.n * kk];
            for i in 0..self.p {
                cp[i * kk..(i + 1) * kk].copy_from_slice(c.row(i));
            }
            self.apply_q_raw(&cp, kk, out, self.par);
            return Ok(());
        }
        // a contiguous view is used as is; only a strided one is copied (n x kk)
        match c.as_slice() {
            Some(cs) => self.apply_q_raw(cs, kk, out, self.par),
            None => self.apply_q_raw(c.to_mat().as_slice(), kk, out, self.par),
        }
        Ok(())
    }

    /// **Collective.** `Q^H B` (`p x kk` with `p` = [`Self::q_cols`], replicated, bitwise identical on every PE) for a distributed `B` with this
    /// PE's `local_rows x kk` block `b`: one all-reduce of `n kk` scalars in the fixed PE order, after an agreement
    /// on the shapes.
    pub fn apply_qh<C: Comm + ?Sized>(
        &self,
        comm: &mut C,
        b: MatRef<'_, S>,
    ) -> Result<Mat<S>, TsqrError> {
        let n = self.n;
        let kk = b.cols();
        let local: Result<(), TsqrError> = if b.rows() != self.local_rows() {
            Err(SolverError::Shape {
                what: "apply_qh rows",
                expected: self.local_rows() as u64,
                got: b.rows() as u64,
            })
        } else {
            Ok(())
        };
        agree(comm, local, false)?;
        check_agreement(comm, &[kk as u64]).map_err(disagree)?;
        // Y_pe = Q_loc^H B (leaves, then up the local tree)
        let nl = self.leaf_taus.len();
        let mut ys: Vec<Vec<S>> = Vec::with_capacity(nl);
        for l in 0..nl {
            let k = self.leaf_rows(l);
            let lo = l * self.chunk;
            let v = &self.data[lo * n..(lo + k) * n];
            // the leaf's rows of B as a view: leaf_apply_qh makes the one working copy (k x kk)
            ys.push(leaf_apply_qh(
                v,
                &self.leaf_taus[l],
                k,
                n,
                b.row_block(lo, k),
                kk,
            ));
        }
        let y = self.local_tree.up_all(ys, n, kk);
        // Z = X_pe^H Y_pe, summed over the PEs
        let mut z = vec![S::zero(); n * kk];
        for i in 0..n {
            for l in 0..n {
                let x = self.x_pe[l * n + i].conj();
                for j in 0..kk {
                    z[i * kk + j] += x * y[l * kk + j];
                }
            }
        }
        let mut w = Vec::with_capacity(n * kk * S::WORDS);
        crate::scalar::push_words(&z, &mut w);
        comm.allreduce_sum(&mut w)?;
        crate::scalar::from_words_into(&w, &mut z);
        // wide input: the rows from p on (zero) are dropped
        z.truncate(self.p * kk);
        Mat::from_row_major(self.p, kk, z).map_err(dense_err)
    }
}

fn disagree(e: CommError) -> TsqrError {
    match e {
        CommError::Disagreement { .. } => {
            SolverError::InvalidInput("tsqr: the column count or the options differ between PEs")
        }
        e => SolverError::from(e),
    }
}

/// `min(m, n)` for `m` global rows and `n` columns.
fn econ(global_rows: u64, n: usize) -> usize {
    global_rows.min(n as u64) as usize
}

/// The first `p` columns of the row-major `rows x n` matrix `src` into `dst` (`rows x p`).
fn copy_cols<S: Copy>(src: &[S], n: usize, p: usize, dst: &mut [S]) {
    for (d, s) in dst.chunks_mut(p.max(1)).zip(src.chunks(n.max(1))) {
        d.copy_from_slice(&s[..p]);
    }
}

/// The first `p` columns of a row-major `rows x n` buffer, in place (no copy when `p == n`).
fn keep_cols<S: Copy>(mut data: Vec<S>, n: usize, p: usize) -> Vec<S> {
    if p == n || n == 0 {
        return data;
    }
    let rows = data.len() / n;
    for i in 0..rows {
        for j in 0..p {
            data[i * p + j] = data[i * n + j];
        }
    }
    data.truncate(rows * p);
    data
}

/// The first `p` rows of `r` (no copy).
fn keep_rows<S: Scalar>(r: Mat<S>, p: usize) -> Mat<S> {
    if p == r.rows() {
        return r;
    }
    let n = r.cols();
    let mut d = r.into_vec();
    d.truncate(p * n);
    Mat::raw(p, n, d)
}

/// Run `work((index, chunk))` over the chunks of `data` (chunk length `len`, at least one element each), in
/// parallel with `par` (and the `rayon` feature).
fn for_each_chunk<S: Send>(
    data: &mut [S],
    len: usize,
    par: bool,
    work: impl Fn((usize, &mut [S])) + Sync + Send,
) {
    if data.is_empty() || len == 0 {
        return;
    }
    #[cfg(feature = "rayon")]
    if par {
        data.par_chunks_mut(len).enumerate().for_each(work);
        return;
    }
    let _ = par;
    data.chunks_mut(len).enumerate().for_each(work);
}

/// [`for_each_chunk`] with a scratch vector per worker (reused across the chunks a worker takes).
fn for_each_chunk_ws<S: Send + Clone>(
    data: &mut [S],
    len: usize,
    par: bool,
    work: impl Fn(&mut Vec<S>, (usize, &mut [S])) + Sync + Send,
) {
    if data.is_empty() || len == 0 {
        return;
    }
    #[cfg(feature = "rayon")]
    if par {
        data.par_chunks_mut(len)
            .enumerate()
            .for_each_init(Vec::new, |ws, c| work(ws, c));
        return;
    }
    let _ = par;
    let mut ws = Vec::new();
    data.chunks_mut(len)
        .enumerate()
        .for_each(|c| work(&mut ws, c));
}

/// `map(index, chunk)` over the chunks of `data`, results in chunk order.
fn map_chunks<S: Send, T: Send>(
    data: &mut [S],
    len: usize,
    par: bool,
    f: impl Fn(usize, &mut [S]) -> T + Sync + Send,
) -> Vec<T> {
    if data.is_empty() || len == 0 {
        return Vec::new();
    }
    #[cfg(feature = "rayon")]
    if par {
        return data
            .par_chunks_mut(len)
            .enumerate()
            .map(|(i, c)| f(i, c))
            .collect();
    }
    let _ = par;
    data.chunks_mut(len)
        .enumerate()
        .map(|(i, c)| f(i, c))
        .collect()
}

// ------------------------------------------------------------------------------------------------ entry points

/// The first agreement: options, shape, finiteness, the gather limit and the layout; then the column count and the
/// options agreed exactly. Returns the leaf size.
fn entry<S: Scalar, C: Comm + ?Sized, O: DistOperator + ?Sized>(
    comm: &mut C,
    a: &O,
    cols: usize,
    data: &[S],
    opts: &TsqrOpts,
) -> Result<usize, TsqrError> {
    let np = comm.size();
    let t = cols * (cols + 1) / 2;
    let local: Result<(), TsqrError> = (|| {
        opts.validate().map_err(SolverError::InvalidOpts)?;
        if cols == 0 {
            return Err(SolverError::InvalidInput("tsqr: zero columns"));
        }
        if np.saturating_mul(t.saturating_mul(S::WORDS) + 1) > opts.gather_max_words {
            return Err(SolverError::Unsupported(
                "tsqr: the all-gather of P n (n + 1) / 2 scalars exceeds gather_max_words",
            ));
        }
        if !data.iter().all(|x| x.is_finite()) {
            return Err(SolverError::Method(TsqrFailure::NonFinite {
                what: "input",
            }));
        }
        Ok(())
    })();
    let _partition = agree_entry(comm, local, a)?;
    let chunk = opts.chunk_rows_for(cols);
    check_agreement(
        comm,
        &[cols as u64, chunk as u64, opts.gather_max_words as u64],
    )
    .map_err(disagree)?;
    Ok(chunk)
}

/// The leaf roots of this PE -> (the local tree, its root), then the gather and the PE-level tree. Returns
/// `(local tree, R, x_pe, counts)`.
#[allow(clippy::type_complexity)]
fn reduce<S: Scalar, C: Comm + ?Sized>(
    comm: &mut C,
    leaf_rs: Vec<(Vec<S>, usize)>,
    n: usize,
    keep_q: bool,
    stats: &mut TsqrStats,
) -> Result<(Tree<S>, Mat<S>, Vec<S>), TsqrError> {
    let (me, np) = (comm.rank(), comm.size());
    let t0 = Instant::now();
    let nleaves = leaf_rs.len();
    let (pe_root, pe_k, local_tree) = Tree::reduce(leaf_rs, n, |_, _| keep_q);
    stats.counts.leaves_local = nleaves as u64;
    stats.counts.merges_local = nleaves.saturating_sub(1) as u64;
    stats.timings.local_tree = t0.elapsed().as_secs_f64();
    // all-gather of the packed upper triangles, each followed by its row count
    let t1 = Instant::now();
    let tw = n * (n + 1) / 2 * S::WORDS + 1;
    let mut buf = vec![0.0f64; np * tw];
    pack_upper(&pe_root, n, &mut buf[me * tw..(me + 1) * tw - 1]);
    buf[(me + 1) * tw - 1] = pe_k as f64;
    comm.allreduce_sum(&mut buf)?;
    stats.counts.gathered_words = buf.len() as u64;
    stats.timings.gather += t1.elapsed().as_secs_f64();
    // the PE-level tree from the gathered buffer only, keeping this PE's path
    let t2 = Instant::now();
    let roots: Vec<(Vec<S>, usize)> = (0..np)
        .map(|p| {
            let k = buf[(p + 1) * tw - 1];
            (
                unpack_upper(&buf[p * tw..(p + 1) * tw - 1], n),
                // a count from the buffer: an integer below n by construction (clamped for safety)
                if k >= 0.0 { (k as usize).min(n) } else { 0 },
            )
        })
        .collect();
    drop(buf);
    let path = tree::path_of(me, np);
    let (r, _, global) = Tree::reduce(roots, n, |level, k| keep_q && path.get(level) == Some(&k));
    stats.counts.merges_tree = np.saturating_sub(1) as u64;
    if !r.iter().all(|x| x.is_finite()) {
        return Err(SolverError::Method(TsqrFailure::NonFinite {
            what: "R factor",
        }));
    }
    let x_pe = if keep_q {
        global.down_one(me, n)
    } else {
        Vec::new()
    };
    stats.timings.tree = t2.elapsed().as_secs_f64();
    Ok((
        local_tree,
        Mat::from_row_major(n, n, r).map_err(dense_err)?,
        x_pe,
    ))
}

fn pack_upper<S: Scalar>(r: &[S], n: usize, out: &mut [f64]) {
    let mut o = 0;
    for i in 0..n {
        for j in i..n {
            r[i * n + j].to_words(&mut out[o..o + S::WORDS]);
            o += S::WORDS;
        }
    }
}

fn unpack_upper<S: Scalar>(w: &[f64], n: usize) -> Vec<S> {
    let mut r = vec![S::zero(); n * n];
    let mut o = 0;
    for i in 0..n {
        for j in i..n {
            r[i * n + j] = S::from_words(&w[o..o + S::WORDS]);
            o += S::WORDS;
        }
    }
    r
}

fn new_stats(np: usize, chunk: usize) -> TsqrStats {
    let mut st = TsqrStats::default();
    st.counts.pes = np as u64;
    st.counts.chunk_rows = chunk as u64;
    st
}

/// The leaf factorizations of a block in place: (the leaf R factors with their row counts, the leaf taus). A PE
/// without rows has one empty leaf (a zero R with row count 0).
#[allow(clippy::type_complexity)]
fn factor_leaves<S: Scalar>(
    data: &mut [S],
    n: usize,
    chunk: usize,
    par: bool,
) -> (Vec<(Vec<S>, usize)>, Vec<Vec<S>>) {
    let res = map_chunks(data, chunk * n, par, |_, blk| {
        let k = blk.len() / n;
        let taus = geqr2(blk, k, n);
        ((leaf_r(blk, k, n), k.min(n)), taus)
    });
    if res.is_empty() {
        return (vec![(vec![S::zero(); n * n], 0)], vec![Vec::new()]);
    }
    res.into_iter().unzip()
}

/// **Collective.** The TSQR of `a`, keeping `Q` implicit: `a` is **consumed** and its storage holds the Householder
/// vectors, so the factors can form `Q` ([`TsqrFactors::form_q`]) or apply `Q` / `Q^H` to other matrices
/// ([`TsqrFactors::apply_q`], [`TsqrFactors::apply_qh`]) as often as needed. Memory: the block plus the small
/// trees; `form_q` allocates a second `local_rows x n` block. When only the explicit `Q` is wanted, use
/// [`tsqr_inplace`], which writes `Q` over `a` (no second block, `a` is borrowed); for `R` alone, [`tsqr_r`] (`a`
/// borrowed and left unchanged). The three give bitwise the same `R`.
///
/// `R` is `p x n` with `p = min(m, n)` (`n x n` unless the input is wide) and bitwise identical on every PE; `Q` has
/// `p` columns (see the [module documentation](self), which also covers the algorithm and determinism).
pub fn tsqr<S: Scalar, C: Comm + ?Sized>(
    comm: &mut C,
    a: DistTallMat<S>,
    opts: &TsqrOpts,
) -> Result<Outcome<TsqrFactors<S>, TsqrStats>, TsqrError> {
    let t0 = Instant::now();
    let chunk = entry(comm, &a, a.cols, &a.data, opts)?;
    let mut out = factor(comm, a, chunk, opts, t0).map_err(|(e, _)| e)?;
    let f = &mut out.result;
    f.r = keep_rows(std::mem::replace(&mut f.r, Mat::zeros(0, 0)), f.p);
    Ok(out)
}

/// After the entry agreement: the factorization. On an error the (partly factored) block is handed back.
fn factor<S: Scalar, C: Comm + ?Sized>(
    comm: &mut C,
    a: DistTallMat<S>,
    chunk: usize,
    opts: &TsqrOpts,
    t0: Instant,
) -> Result<Outcome<TsqrFactors<S>, TsqrStats>, (TsqrError, Vec<S>)> {
    let mut stats = new_stats(comm.size(), chunk);
    stats.timings.gather = t0.elapsed().as_secs_f64();
    let n = a.cols;
    let DistTallMat {
        global_rows,
        range,
        mut data,
        ..
    } = a;
    let t1 = Instant::now();
    let (leaf_rs, leaf_taus) = factor_leaves(&mut data, n, chunk, opts.par);
    stats.timings.leaves = t1.elapsed().as_secs_f64();
    let (local_tree, r, x_pe) = match reduce(comm, leaf_rs, n, true, &mut stats) {
        Ok(v) => v,
        Err(e) => return Err((e, data)),
    };
    Ok(Outcome::new(
        TsqrFactors {
            n,
            global_rows,
            p: econ(global_rows, n),
            range,
            chunk,
            par: opts.par,
            data,
            leaf_taus,
            local_tree,
            x_pe,
            r,
        },
        stats,
        false,
    ))
}

/// **Collective.** `R` only, from a borrowed block (one leaf copied at a time per worker; `a` is unchanged). `R` is
/// `p x n` (`p = min(m, n)`), bitwise equal to [`tsqr`]'s.
pub fn tsqr_r<S: Scalar, C: Comm + ?Sized>(
    comm: &mut C,
    a: TallRef<'_, S>,
    opts: &TsqrOpts,
) -> Result<Outcome<Mat<S>, TsqrStats>, TsqrError> {
    let t0 = Instant::now();
    let chunk = entry(comm, &a, a.cols, a.data, opts)?;
    let mut stats = new_stats(comm.size(), chunk);
    stats.timings.gather = t0.elapsed().as_secs_f64();
    let n = a.cols;
    let t1 = Instant::now();
    let nl = a.data.len().div_ceil(chunk * n);
    // the input is borrowed: each worker factors a copy of its leaf in one reused workspace (chunk x n)
    let leaf = |ws: &mut Vec<S>, l: usize| {
        let lo = l * chunk * n;
        let hi = (lo + chunk * n).min(a.data.len());
        ws.clear();
        ws.extend_from_slice(&a.data[lo..hi]);
        let k = ws.len() / n;
        geqr2(ws, k, n);
        (leaf_r(ws, k, n), k.min(n))
    };
    #[cfg(feature = "rayon")]
    let mut leaf_rs: Vec<(Vec<S>, usize)> = if opts.par {
        (0..nl)
            .into_par_iter()
            .map_init(Vec::new, |ws, l| leaf(ws, l))
            .collect()
    } else {
        let mut ws = Vec::new();
        (0..nl).map(|l| leaf(&mut ws, l)).collect()
    };
    #[cfg(not(feature = "rayon"))]
    let mut leaf_rs: Vec<(Vec<S>, usize)> = {
        let mut ws = Vec::new();
        (0..nl).map(|l| leaf(&mut ws, l)).collect()
    };
    if leaf_rs.is_empty() {
        leaf_rs.push((vec![S::zero(); n * n], 0));
    }
    stats.timings.leaves = t1.elapsed().as_secs_f64();
    let (_, r, _) = reduce(comm, leaf_rs, n, false, &mut stats)?;
    Ok(Outcome::new(
        keep_rows(r, econ(a.global_rows, n)),
        stats,
        false,
    ))
}

/// **Collective.** The TSQR of `a` in place, the memory-reuse form of [`tsqr`]: `a` is **borrowed mutably** and on
/// return holds this PE's rows of the explicit thin `Q` (`local_rows x p`, the same shape unless the input is wide),
/// and the result is `R` (`p x n`, bitwise identical on every PE and to [`tsqr`]'s). `Q` comes out bitwise equal to
/// [`TsqrFactors::form_q`], without a second `local_rows x n` block (transient memory: one leaf per worker), but no
/// factors are kept, so `Q` cannot be applied to other matrices afterwards (use [`tsqr`] for that). For wide input
/// (`m < n`) `Q` and `R` are economy-sized: `a.cols()` becomes `p = min(m, n)` and `R` is `p x n`.
///
/// On an argument error `a` is unchanged; on a later error (a non-finite `R`) it holds partial results.
pub fn tsqr_inplace<S: Scalar, C: Comm + ?Sized>(
    comm: &mut C,
    a: &mut DistTallMat<S>,
    opts: &TsqrOpts,
) -> Result<Outcome<Mat<S>, TsqrStats>, TsqrError> {
    let t00 = Instant::now();
    let chunk = entry(comm, &*a, a.cols, &a.data, opts)?;
    let tmp = DistTallMat {
        global_rows: a.global_rows,
        cols: a.cols,
        range: a.range.clone(),
        data: std::mem::take(&mut a.data),
    };
    let out = match factor(comm, tmp, chunk, opts, t00) {
        Ok(o) => o,
        Err((e, data)) => {
            a.data = data;
            return Err(e);
        }
    };
    let Outcome {
        result: mut f,
        mut stats,
        ..
    } = out;
    let t0 = Instant::now();
    let root = std::mem::take(&mut f.x_pe);
    // wide input: Q's columns from p on are zero and are dropped (a.cols becomes p)
    a.data = keep_cols(q_times_into_storage(&mut f, root, opts.par), f.n, f.p);
    a.cols = f.p;
    stats.timings.form_q = t0.elapsed().as_secs_f64();
    Ok(Outcome::new(keep_rows(f.r, f.p), stats, false))
}

/// Crate-internal **collective**: [`tsqr_inplace`] without its entry agreement, for a caller that agreed the column
/// count, the options and the layout once at its own entry (the eigensolvers, which call it every iteration, so the
/// per-call agreement is paid once per solve). A non-finite input shows up as a non-finite `R` (`NonFinite`, on every
/// PE alike: `R` is replicated). The same bits as `tsqr_inplace`.
pub(crate) fn tsqr_inplace_agreed<S: Scalar, C: Comm + ?Sized>(
    comm: &mut C,
    a: &mut DistTallMat<S>,
    opts: &TsqrOpts,
) -> Result<Mat<S>, TsqrError> {
    let t00 = Instant::now();
    let chunk = opts.chunk_rows_for(a.cols);
    let tmp = DistTallMat {
        global_rows: a.global_rows,
        cols: a.cols,
        range: a.range.clone(),
        data: std::mem::take(&mut a.data),
    };
    let out = match factor(comm, tmp, chunk, opts, t00) {
        Ok(o) => o,
        Err((e, data)) => {
            a.data = data;
            return Err(e);
        }
    };
    let Outcome { result: mut f, .. } = out;
    let root = std::mem::take(&mut f.x_pe);
    // wide input trims to p columns as in `tsqr_inplace` (the eigensolvers never pass one: block <= global rows)
    a.data = keep_cols(q_times_into_storage(&mut f, root, opts.par), f.n, f.p);
    a.cols = f.p;
    Ok(keep_rows(f.r, f.p))
}

/// `Q C` (`local_rows x n`, for an `n x n` matrix `C` given as this PE's root `X_pe C`) written over the
/// factors' own storage, leaf by leaf: each worker copies its leaf's reflectors into one reused workspace
/// (`chunk x n`) and overwrites the leaf. Consumes the reflectors; no second `local_rows x n` block.
fn q_times_into_storage<S: Scalar>(f: &mut TsqrFactors<S>, root: Vec<S>, par: bool) -> Vec<S> {
    let n = f.n;
    let ys = f.local_tree.down_all(root, n, n);
    let chunk = f.chunk;
    let lr = f.local_rows();
    let taus = std::mem::take(&mut f.leaf_taus);
    let mut data = std::mem::take(&mut f.data);
    if lr > 0 {
        for_each_chunk_ws(&mut data, chunk * n, par, |ws, (l, blk)| {
            let k = blk.len() / n;
            ws.clear();
            ws.extend_from_slice(blk);
            leaf_apply_q(ws, &taus[l], k, n, &ys[l], n, blk);
        });
    }
    data
}

// ------------------------------------------------------------------------------------------------ SVD

/// Options of [`tall_svd`].
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct TallSvdOpts {
    /// The TSQR options.
    pub tsqr: TsqrOpts,
    /// The small SVD of R (default: `compute_u = false`, `compute_v = true`).
    pub svd: SvdOpts,
    /// Keep `R` in the result (default false).
    pub keep_r: bool,
}

impl Default for TallSvdOpts {
    fn default() -> Self {
        Self {
            tsqr: TsqrOpts::default(),
            svd: SvdOpts::default().with_compute_u(false),
            keep_r: false,
        }
    }
}

impl TallSvdOpts {
    /// The defaults.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    /// Set the TSQR options.
    #[must_use]
    pub fn with_tsqr(mut self, v: TsqrOpts) -> Self {
        self.tsqr = v;
        self
    }
    /// Set the small-SVD options.
    #[must_use]
    pub fn with_svd(mut self, v: SvdOpts) -> Self {
        self.svd = v;
        self
    }
    /// Set `svd.compute_u` (whether `U = Q U_R` is formed; default false).
    #[must_use]
    pub fn with_compute_u(mut self, v: bool) -> Self {
        self.svd.compute_u = v;
        self
    }

    /// Set `keep_r`.
    #[must_use]
    pub fn with_keep_r(mut self, v: bool) -> Self {
        self.keep_r = v;
        self
    }
    /// Both option sets valid.
    pub fn validate(&self) -> Result<(), &'static str> {
        self.tsqr.validate()?;
        self.svd.validate()
    }
}

/// The SVD of a tall matrix, `A = U diag(sigma) V^H`.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct TallSvd<S> {
    /// The `p = min(m, n)` singular values, descending; bitwise identical on every PE.
    pub sigma: Vec<f64>,
    /// `n x p`, columns in the order of `sigma`, replicated (with `svd.compute_v`).
    pub v: Option<Mat<S>>,
    /// This PE's rows of `U = Q U_R` (`local_rows x p`, with `svd.compute_u`).
    pub u: Option<DistTallMat<S>>,
    /// `R` (`p x n`, with `keep_r`).
    pub r: Option<Mat<S>>,
    /// The global row count `m`.
    pub global_rows: u64,
    /// The column count `n` (for `RankTol::Roundoff`'s `max(m, n)`).
    cols: usize,
    /// Wide input with `svd.compute_v`: the orthogonal complement of `v` (`n x (n - p)`), for `null_space`.
    v_rest: Option<Mat<S>>,
}

/// The relative singular-value cutoff of the reference TSQR analysis, `1e-11`: `sigma_i` counts toward the numerical
/// rank when `sigma_i > RANK_RTOL * sigma_1`, so directions with a condition number above `1e11` count as null. It is
/// about `4.5e4 eps`, well above the TSQR backward error (`sqrt(m n) u`, which reaches it only at `m n` near `8e9`),
/// and it is the threshold of the `rank` field in the `s4-oracle` reference cases. Not a default (a silent default
/// would decide science results): pass it explicitly as `RankTol::Relative(RANK_RTOL)`.
pub const RANK_RTOL: f64 = 1e-11;

/// The numerical-rank threshold (no default: the caller states it; [`RANK_RTOL`] is the reference relative cutoff).
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum RankTol {
    /// `sigma_i > rtol sigma_1`.
    Relative(f64),
    /// `sigma_i > atol`.
    Absolute(f64),
    /// `sigma_i > max(m, n) eps sigma_1` with `eps = f64::EPSILON = 2^-52` (machine epsilon, **not** the unit
    /// roundoff `u = eps / 2`): exactly `numpy.linalg.matrix_rank`'s default threshold.
    Roundoff,
}

impl RankTol {
    /// `Relative` and `Absolute` need a finite tolerance `>= 0` (a NaN would give rank 0 and a negative one rank
    /// `n` without notice).
    pub fn validate(&self) -> Result<(), &'static str> {
        match *self {
            RankTol::Relative(r) if !(r.is_finite() && r >= 0.0) => {
                Err("RankTol::Relative: the tolerance must be finite and >= 0")
            }
            RankTol::Absolute(a) if !(a.is_finite() && a >= 0.0) => {
                Err("RankTol::Absolute: the tolerance must be finite and >= 0")
            }
            _ => Ok(()),
        }
    }
}

impl<S: Scalar> TallSvd<S> {
    /// This PE's rows of `U` as a view (`local_rows x p`, contiguous row-major, no copy), or `None` without
    /// `svd.compute_u`. Global row `i` of `U` is row `i - rows.start` of the view, `rows` being the field `u`'s
    /// [`DistTallMat::rows`]. For an owned matrix without a copy use [`Self::into_u`].
    pub fn u(&self) -> Option<MatRef<'_, S>> {
        self.u.as_ref().map(DistTallMat::local)
    }

    /// This PE's rows of `U` as an owned `local_rows x p` matrix, moved out (no copy), or `None` without
    /// `svd.compute_u`. Consumes the result; to keep `sigma` and `V`, take them first
    /// (`let TallSvd { sigma, v, u, .. } = s;`), or use `s.u.take().map(DistTallMat::into_mat)`.
    pub fn into_u(self) -> Option<Mat<S>> {
        self.u.map(DistTallMat::into_mat)
    }

    /// The numerical rank: the count of `sigma_i` above the threshold (0 if `sigma_1 = 0`). Local, deterministic.
    /// `InvalidOpts` if the tolerance fails [`RankTol::validate`].
    pub fn rank(&self, tol: RankTol) -> Result<usize, DenseError> {
        tol.validate().map_err(DenseError::InvalidOpts)?;
        let Some(&s1) = self.sigma.first() else {
            return Ok(0);
        };
        let n = self.cols as f64;
        let thr = match tol {
            RankTol::Relative(r) => r * s1,
            RankTol::Absolute(a) => a,
            RankTol::Roundoff => (self.global_rows as f64).max(n) * f64::EPSILON * s1,
        };
        if s1 == 0.0 {
            return Ok(0);
        }
        Ok(self.sigma.iter().filter(|&&s| s > thr).count())
    }

    /// The column count `n` of `A`.
    pub fn cols(&self) -> usize {
        self.cols
    }

    /// The null space (`n x (n - rank)`, orthonormal columns), or `None` without `V`: the columns `rank..p` of `V`,
    /// and for wide input (`m < n`) also the `n - p` directions orthogonal to all of `V` (kept inside the result),
    /// so it spans the whole null space. Errors as [`Self::rank`].
    pub fn null_space(&self, tol: RankTol) -> Result<Option<Mat<S>>, DenseError> {
        let r = self.rank(tol)?;
        let Some(v) = self.v.as_ref() else {
            return Ok(None);
        };
        let (n, p) = (v.rows(), v.cols());
        let rest = self.v_rest.as_ref();
        let mut out = Mat::zeros(n, n - r);
        for i in 0..n {
            for j in r..n {
                let x = match rest {
                    Some(w) if j >= p => w.get(i, j - p),
                    _ => v.get(i, j),
                };
                out.as_mut_slice()[i * (n - r) + (j - r)] = x;
            }
        }
        Ok(Some(out))
    }
}

/// **Collective.** TSQR, then the SVD of `R` on every PE (redundant and bitwise identical, no further
/// communication); `U = Q U_R` with `svd.compute_u`. `a` is consumed (`U` is written over its storage).
///
/// Shapes, with `p = min(m, n)` (`= n` unless the input is wide): `p` singular values, `V` `n x p`, `U`
/// `local_rows x p`, `R` `p x n` (economy, like numpy `full_matrices=False`). [`TallSvd::null_space`] spans the
/// whole null space even for wide input (with the orthogonal complement of `V`, kept inside the result).
pub fn tall_svd<S: Scalar, C: Comm + ?Sized>(
    comm: &mut C,
    a: DistTallMat<S>,
    opts: &TallSvdOpts,
) -> Result<Outcome<TallSvd<S>, TsqrStats>, TsqrError> {
    let local = opts.validate().map_err(SolverError::InvalidOpts);
    agree(comm, local, false)?;
    let global_rows = a.global_rows;
    let Outcome {
        result: mut f,
        mut stats,
        ..
    } = tsqr(comm, a, &opts.tsqr)?;
    let (n, p) = (f.n, f.p);
    let t0 = Instant::now();
    // the SVD of the p x n R: for m >= n the square one, for wide input the economy one (p values, V n x p)
    let small = svd(f.r.as_ref(), &opts.svd).map_err(dense_err)?;
    stats.counts.svd_sweeps = small.sweeps as u64;
    stats.timings.svd = t0.elapsed().as_secs_f64();
    let t1 = Instant::now();
    // U = Q U_R written over A's storage (the reflectors are consumed): one local block, not two
    let u = match &small.u {
        Some(ur) => {
            // root = X_pe [U_R 0; 0 0] (n x n; U_R is p x p, the whole n x n unless the input is wide)
            let mut root = vec![S::zero(); n * n];
            for i in 0..n {
                for l in 0..p {
                    let x = f.x_pe[i * n + l];
                    for j in 0..p {
                        root[i * n + j] += x * ur.as_slice()[l * p + j];
                    }
                }
            }
            // wide input: U's columns from p on (those of the zero singular values) are dropped
            let out = keep_cols(q_times_into_storage(&mut f, root, opts.tsqr.par), n, p);
            Some(DistTallMat::from_local(global_rows, f.range.clone(), p, out).map_err(dense_err)?)
        }
        None => None,
    };
    stats.timings.form_q = t1.elapsed().as_secs_f64();
    // wide input: the null-space directions beyond the economy V (its orthogonal complement), for null_space
    let v_rest = match &small.v {
        Some(v) if p < n => Some(crate::dense::svd::orth_complement(v)),
        _ => None,
    };
    Ok(Outcome::new(
        TallSvd {
            sigma: small.sigma,
            v: small.v,
            u,
            r: opts.keep_r.then_some(f.r),
            global_rows,
            cols: n,
            v_rest,
        },
        stats,
        false,
    ))
}
