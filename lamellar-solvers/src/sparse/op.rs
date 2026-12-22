//! [`CsrOperator`]: a row-distributed floating-point CSR matrix (`f64` or [`c64`](crate::c64)) as a
//! [`LinearOperator`], with a native [`apply_block`](LinearOperator::apply_block) (SpMM).
//!
//! # Summation order (P-independent products)
//!
//! Each stored row keeps its entries in **global** column order, and every product row is summed in that order,
//! starting from zero: `y[i, j] = (((0 + a_1 x_1j) + a_2 x_2j) + ...)`. Where `x_c` comes from (this PE's block or
//! a ghost fetched from another PE) does not enter the arithmetic, so every product row is bitwise the same for any
//! row split, PE count, thread count and backend. (`DistCsr` re-sorts rows by local index, owned columns first,
//! which makes a floating-point row sum depend on P; this operator does not.) Threads split rows only.
//!
//! # Communication
//!
//! One halo publication per product (feature `lamellar`, more than one PE): the `x` block is written once into the
//! publish array (the one copy per product), the ghost rows this PE's rows read are fetched by one-sided gets into a
//! persistent ghost workspace, and `y` is written directly. The halo is allocated once at `max_width` columns;
//! products of `b <= max_width` columns publish and fetch `b` columns only
//! ([`Halo::with_published_width`](crate::dist::Halo::with_published_width)), wider ones run in column groups
//! (the same bits: columns are independent). The operator is `Infallible` after construction, so solvers skip the
//! per-product error agreement.

#![forbid(unsafe_code)]

use super::CsrMatrix;
use crate::comm::{Comm, ReduceOp};
use crate::eigen::EigenFailure;
use crate::error::SolverError;
use crate::layout::{DistOperator, Partition};
use crate::linear::{LinearOperator, OpProps};
use crate::scalar::Scalar;
use std::convert::Infallible;
use std::ops::Range;

#[cfg(feature = "lamellar")]
use crate::comm::TeamComm;
#[cfg(feature = "lamellar")]
use crate::dist::{Halo, HaloOpts, HaloPlan, Run};
#[cfg(feature = "rayon")]
use rayon::prelude::*;

/// The error of the operator constructors (no operator error exists yet; the family failure is the eigensolvers').
pub type CsrOpError = SolverError<Infallible, EigenFailure>;

/// The team handle an operator's halo is allocated over (crate-internal; nothing without `lamellar`).
#[cfg(feature = "lamellar")]
pub(crate) type TeamArc = std::sync::Arc<lamellar::LamellarTeam>;
/// The team handle an operator's halo is allocated over (crate-internal; nothing without `lamellar`).
#[cfg(not(feature = "lamellar"))]
pub(crate) type TeamArc = ();

/// Rows per parallel task of the product (threads split rows only; the bits do not depend on it).
#[cfg(feature = "rayon")]
const ROW_TASK: usize = 256;

/// A row-distributed CSR matrix as a [`LinearOperator<S>`], for `S = f64` or `c64`. Rows keep global column order
/// (see the [module documentation](self)). Square, with the same row and column layout (the `x` and `y` of a
/// product share the operator's [`Partition`]).
pub struct CsrOperator<S: Scalar> {
    part: Partition,
    #[allow(dead_code)] // used by BlockReduction
    me: usize,
    range: Range<u64>,
    /// local row pointers
    indptr: Vec<usize>,
    /// global column of every entry, ascending within a row
    cols: Vec<u64>,
    /// the values
    vals: Vec<S>,
    /// per entry: `< n_own` a local row of `x`, otherwise `n_own + g` with `g` the ghost slot
    loc: Vec<u32>,
    n_own: usize,
    /// the global columns of the ghost slots, ascending
    ghosts: Vec<u64>,
    props: OpProps,
    max_width: usize,
    hash: u64,
    par: bool,
    #[cfg(feature = "lamellar")]
    halo: Option<Halo<f64>>,
    /// ghost rows of the last product (scratch, `ghosts.len() * width * S::WORDS` words)
    #[cfg(feature = "lamellar")]
    gbuf: Vec<f64>,
}

impl<S: Scalar> std::fmt::Debug for CsrOperator<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CsrOperator")
            .field("global_len", &self.part.n())
            .field("range", &self.range)
            .field("nnz_local", &self.cols.len())
            .field("ghosts", &self.ghosts.len())
            .field("max_width", &self.max_width)
            .field("props", &self.props)
            .finish()
    }
}

/// The hash of one stored row (global row, columns, value bits): FNV-1a over the words, then mixed, so that the
/// wrapping sum over all rows identifies the matrix independently of the row split.
fn row_hash<S: Scalar>(row: u64, cols: &[u64], vals: &[S]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |w: u64| {
        for k in 0..8 {
            h ^= (w >> (8 * k)) & 0xff;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    eat(row);
    let mut w = [0.0f64; 2];
    for (c, v) in cols.iter().zip(vals) {
        eat(*c);
        v.to_words(&mut w);
        for x in &w[..S::WORDS] {
            eat(x.to_bits());
        }
    }
    crate::seed::mix(h)
}

/// Local checks of the rows: CSR structure (sorted unique columns in range, no stored zeros), finite values, the
/// row count of this PE.
fn check_rows<S: Scalar>(local: &CsrMatrix<S>, rows: usize, n: u64) -> Result<(), CsrOpError> {
    if local.nrows != rows {
        return Err(SolverError::Shape {
            what: "CsrOperator local rows",
            expected: rows as u64,
            got: local.nrows as u64,
        });
    }
    if local.ncols as u64 != n {
        return Err(SolverError::Shape {
            what: "CsrOperator columns (the global length)",
            expected: n,
            got: local.ncols as u64,
        });
    }
    let bad = SolverError::InvalidInput(
        "CsrOperator: malformed CSR rows (indptr, sorted unique columns in range, no stored zeros)",
    );
    let nnz = local.indices.len();
    if local.vals.len() != nnz
        || local.indptr.len() != local.nrows + 1
        || local.indptr[0] != 0
        || local.indptr[local.nrows] != nnz as u64
        || local.indptr.windows(2).any(|w| w[0] > w[1])
    {
        return Err(bad);
    }
    for i in 0..local.nrows {
        let (c, v) = local.row(i);
        if c.windows(2).any(|w| w[0] >= w[1])
            || c.last().is_some_and(|&x| x as u64 >= n)
            || v.iter().any(|x| x.abs2() == 0.0 && x.is_finite())
        {
            return Err(bad);
        }
    }
    if !local.vals.iter().all(|v| v.is_finite()) {
        return Err(SolverError::Method(EigenFailure::NonFinite {
            what: "CsrOperator values",
        }));
    }
    Ok(())
}

impl<S: Scalar> CsrOperator<S> {
    /// The operator on one PE (no communication): all `local.nrows` rows, square (`ncols == nrows`). `props` are the
    /// declared properties (not checked).
    pub fn serial(local: CsrMatrix<S>, props: OpProps) -> Result<Self, CsrOpError> {
        let n = local.nrows as u64;
        check_rows(&local, local.nrows, n)?;
        let part = Partition::from_offsets(vec![0, n]).map_err(SolverError::from)?;
        let mut op = Self::build(part, 0, local, props, 1);
        op.hash = op.local_hash();
        Ok(op)
    }

    /// **Collective.** From this PE's rows `rows.range(me)` with **global** column indices (`local.ncols ==
    /// cols.n()`), as `DistCsr::from_local_rows`. The operator is square with one layout: `cols` must equal `rows`
    /// (`InvalidInput` otherwise). `max_width` (>= 1) is the widest product published at once (the halo's capacity
    /// in columns); wider products run in column groups. Local errors (layouts, CSR structure, non-finite values)
    /// are agreed: that PE gets its error, the others `Remote`. Costs: one agreement, one hash all-reduce, the
    /// collective halo allocation.
    #[cfg(feature = "lamellar")]
    pub fn from_local_rows(
        comm: &mut TeamComm,
        rows: Partition,
        cols: Partition,
        local: CsrMatrix<S>,
        props: OpProps,
        max_width: usize,
    ) -> Result<Self, CsrOpError> {
        let team = comm.team().clone();
        Self::assemble(comm, Some(&team), rows, cols, local, props, max_width)
    }

    /// Crate-internal **collective**: [`CsrOperator::from_local_rows`] over any communicator, with the team of the
    /// halo given separately (required for more than one PE; the eigensolvers build reduced operators on the team of
    /// the operators they were given).
    pub(crate) fn assemble<C: Comm + ?Sized>(
        comm: &mut C,
        team: Option<&TeamArc>,
        rows: Partition,
        cols: Partition,
        local: CsrMatrix<S>,
        props: OpProps,
        max_width: usize,
    ) -> Result<Self, CsrOpError> {
        let (me, np) = (comm.rank(), comm.size());
        let check = (|| {
            if rows.np() != np {
                return Err(SolverError::InvalidInput(
                    "CsrOperator: the row layout does not match the team",
                ));
            }
            if rows != cols {
                return Err(SolverError::InvalidInput(
                    "CsrOperator: the column layout must equal the row layout (a square operator)",
                ));
            }
            if max_width == 0 {
                return Err(SolverError::InvalidInput(
                    "CsrOperator: max_width must be at least 1",
                ));
            }
            check_rows(&local, rows.len_of(me), rows.n())
        })();
        crate::error::agree_result(comm, check)?;
        // the same layout and width on every PE
        let mut h = vec![
            rows.n(),
            crate::seed::mix(
                rows.offsets()
                    .iter()
                    .fold(0u64, |a, &o| crate::seed::mix(a ^ o)),
            ),
            max_width as u64,
        ];
        let mine = h.clone();
        comm.allreduce_u64(&mut h, ReduceOp::Max)?;
        crate::error::agree_result(
            comm,
            if h == mine {
                Ok(())
            } else {
                Err(SolverError::InvalidInput(
                    "CsrOperator: the PEs passed different layouts or max_width",
                ))
            },
        )?;
        let mut op = Self::build(rows, me, local, props, max_width);
        let mut hw = [op.local_hash()];
        comm.allreduce_u64(&mut hw, ReduceOp::Sum)?;
        op.hash = hw[0];
        #[cfg(not(feature = "lamellar"))]
        if np > 1 {
            let _ = team;
            return Err(SolverError::Unsupported(
                "CsrOperator: more than one PE needs the lamellar feature",
            ));
        }
        #[cfg(feature = "lamellar")]
        if np > 1 {
            let Some(team) = team else {
                return Err(SolverError::Unsupported(
                    "CsrOperator: more than one PE needs the operator's team",
                ));
            };
            let runs: Vec<Run> = op
                .ghost_runs()
                .into_iter()
                .map(|(start, len)| Run { start, len })
                .collect();
            let plan =
                HaloPlan::build(&op.part, me, 0, 0, |_| runs.clone()).map_err(SolverError::from)?;
            let halo = Halo::new(
                team,
                op.part.clone(),
                plan,
                max_width * S::WORDS,
                HaloOpts::default(),
            )
            .map_err(SolverError::from)?;
            op.halo = Some(halo);
        }
        Ok(op)
    }

    /// Local: the operator's data from checked rows.
    fn build(
        part: Partition,
        me: usize,
        local: CsrMatrix<S>,
        props: OpProps,
        max_width: usize,
    ) -> Self {
        let range = part.range(me);
        let n_own = (range.end - range.start) as usize;
        let cols: Vec<u64> = local.indices.iter().map(|&c| c as u64).collect();
        let mut ghosts: Vec<u64> = cols
            .iter()
            .copied()
            .filter(|c| !range.contains(c))
            .collect();
        ghosts.sort_unstable();
        ghosts.dedup();
        let loc: Vec<u32> = cols
            .iter()
            .map(|&c| {
                if range.contains(&c) {
                    (c - range.start) as u32
                } else {
                    (n_own + ghosts.partition_point(|&g| g < c)) as u32
                }
            })
            .collect();
        let indptr = local.indptr.iter().map(|&p| p as usize).collect();
        Self {
            part,
            me,
            range,
            indptr,
            cols,
            vals: local.vals,
            loc,
            n_own,
            ghosts,
            props,
            max_width,
            hash: 0,
            par: false,
            #[cfg(feature = "lamellar")]
            halo: None,
            #[cfg(feature = "lamellar")]
            gbuf: Vec::new(),
        }
    }

    /// The ghost columns as runs of consecutive columns `(start, len)`, ascending.
    #[cfg(feature = "lamellar")]
    fn ghost_runs(&self) -> Vec<(u64, usize)> {
        let mut out: Vec<(u64, usize)> = Vec::new();
        for &g in &self.ghosts {
            match out.last_mut() {
                Some((s, l)) if *s + *l as u64 == g => *l += 1,
                _ => out.push((g, 1)),
            }
        }
        out
    }

    fn local_hash(&self) -> u64 {
        let mut h = 0u64;
        for i in 0..self.indptr.len().saturating_sub(1) {
            let r = self.indptr[i]..self.indptr[i + 1];
            h = h.wrapping_add(row_hash(
                self.range.start + i as u64,
                &self.cols[r.clone()],
                &self.vals[r],
            ));
        }
        h
    }

    /// Run the local products on the caller's rayon pool (default `false`; it never changes results).
    #[must_use]
    pub fn with_par(mut self, par: bool) -> Self {
        self.par = par;
        self
    }

    /// Local: this PE's largest absolute row sum `max_i sum_j |a_ij|` (Gershgorin: the maximum over the PEs bounds
    /// `||A||_2` for a Hermitian A; reduce it with the caller's communicator).
    pub fn local_abs_row_sum_max(&self) -> f64 {
        (0..self.indptr.len().saturating_sub(1))
            .map(|i| {
                self.vals[self.indptr[i]..self.indptr[i + 1]]
                    .iter()
                    .map(|v| v.abs())
                    .sum::<f64>()
            })
            .fold(0.0, f64::max)
    }

    /// The identity hash of the global matrix (pattern and value bits, independent of the row split; the same on
    /// every PE). Also in [`DistOperator::identity_entries`] as `csr_hash`.
    pub fn ident(&self) -> u64 {
        self.hash
    }

    /// The row layout.
    pub fn partition(&self) -> &Partition {
        &self.part
    }

    /// Stored entries on this PE.
    pub fn local_nnz(&self) -> usize {
        self.cols.len()
    }

    /// The widest product published at once.
    pub fn max_width(&self) -> usize {
        self.max_width
    }

    /// Local row `i` of this PE (global row `local_range().start + i`): its global columns (ascending) and values.
    pub fn local_row(&self, i: usize) -> (&[u64], &[S]) {
        let r = self.indptr[i]..self.indptr[i + 1];
        (&self.cols[r.clone()], &self.vals[r])
    }

    /// The rank of this PE in the operator's team.
    #[allow(dead_code)] // used by BlockReduction
    pub(crate) fn me(&self) -> usize {
        self.me
    }

    /// The team (more than one PE).
    #[cfg(feature = "lamellar")]
    pub(crate) fn team(&self) -> Option<&TeamArc> {
        self.halo.as_ref().map(|h| h.team())
    }

    /// The team of the operator's halo (none without `lamellar`).
    #[cfg(not(feature = "lamellar"))]
    pub(crate) fn team(&self) -> Option<&TeamArc> {
        None
    }

    /// `y[:, c0..c0+w] = A x[:, c0..c0+w]` for the row-major `n x b` blocks, with the ghost rows of those columns in
    /// `gw` (`ghosts.len() x w` scalars as words).
    fn spmm_local(&self, b: usize, c0: usize, w: usize, x: &[S], gw: &[f64], y: &mut [S]) {
        let n = self.n_own;
        let nw = S::WORDS;
        let row = |i: usize, yr: &mut [S]| {
            let out = &mut yr[c0..c0 + w];
            for o in out.iter_mut() {
                *o = S::zero();
            }
            for k in self.indptr[i]..self.indptr[i + 1] {
                let a = self.vals[k];
                let l = self.loc[k] as usize;
                if l < n {
                    let xr = &x[l * b + c0..l * b + c0 + w];
                    for (o, xv) in out.iter_mut().zip(xr) {
                        *o += a * *xv;
                    }
                } else {
                    let g = (l - n) * w * nw;
                    let xr = &gw[g..g + w * nw];
                    for (j, o) in out.iter_mut().enumerate() {
                        *o += a * S::from_words(&xr[j * nw..(j + 1) * nw]);
                    }
                }
            }
        };
        if n == 0 || b == 0 {
            return;
        }
        #[cfg(feature = "rayon")]
        if self.par {
            y.par_chunks_mut(ROW_TASK * b)
                .enumerate()
                .for_each(|(t, yc)| {
                    for (r, yr) in yc.chunks_mut(b).enumerate() {
                        row(t * ROW_TASK + r, yr);
                    }
                });
            return;
        }
        for (i, yr) in y.chunks_mut(b).enumerate() {
            row(i, yr);
        }
    }

    /// One product of columns `c0..c0 + w` (`w <= max_width`): publish, fetch the ghosts, compute.
    fn product_group(&mut self, b: usize, c0: usize, w: usize, x: &[S], y: &mut [S]) {
        #[cfg(feature = "lamellar")]
        if let Some(mut halo) = self.halo.take() {
            let mut gbuf = std::mem::take(&mut self.gbuf);
            let ng = self.ghosts.len();
            gbuf.resize(ng * w * S::WORDS, 0.0);
            let r = halo.with_published_scalar_rows(
                x,
                b,
                c0,
                w,
                |p| -> Result<(), crate::dist::DistError> {
                    if p.parts() > 0 {
                        let v = p.fetch_part(0)?;
                        let gs = v.ghost_slice();
                        let len = gbuf.len().min(gs.len());
                        gbuf[..len].copy_from_slice(&gs[..len]);
                    }
                    Ok(())
                },
            );
            self.halo = Some(halo);
            // a fetch cannot fail for a plan built from the operator's own ghost runs; if the runtime fails, the
            // ghosts are NaN so that the solver reports a non-finite value on this PE (Infallible operator)
            if !matches!(r, Ok(Ok(()))) {
                gbuf.iter_mut().for_each(|g| *g = f64::NAN);
            }
            self.spmm_local(b, c0, w, x, &gbuf, y);
            self.gbuf = gbuf;
            return;
        }
        self.spmm_local(b, c0, w, x, &[], y);
    }
}

impl<S: Scalar> DistOperator for CsrOperator<S> {
    fn global_len(&self) -> u64 {
        self.part.n()
    }
    fn local_range(&self) -> Range<u64> {
        self.range.clone()
    }
    fn identity_entries(&self) -> Vec<(String, String)> {
        vec![("csr_hash".to_string(), format!("{:016x}", self.hash))]
    }
}

impl<S: Scalar> LinearOperator<S> for CsrOperator<S> {
    type Error = Infallible;
    fn apply(&mut self, x: &[S], y: &mut [S]) -> Result<(), Infallible> {
        self.apply_block(1, x, y)
    }
    /// The SpMM: column groups of at most `max_width`, each one halo publication; every row summed in global column
    /// order (the bits of the column loop).
    fn apply_block(&mut self, b: usize, x: &[S], y: &mut [S]) -> Result<(), Infallible> {
        let mut c0 = 0;
        while c0 < b {
            let w = (b - c0).min(self.max_width);
            self.product_group(b, c0, w, x, y);
            c0 += w;
        }
        Ok(())
    }
    fn properties(&self) -> OpProps {
        self.props
    }
    fn diagonal(&self, d: &mut [S]) -> Option<()> {
        for (i, di) in d.iter_mut().enumerate().take(self.n_own) {
            let (c, v) = self.local_row(i);
            let g = self.range.start + i as u64;
            *di = match c.binary_search(&g) {
                Ok(k) => v[k],
                Err(_) => S::zero(),
            };
        }
        Some(())
    }
}
