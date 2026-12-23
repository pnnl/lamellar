//! Multigrid: the V-cycle driver over a [`Hierarchy`] of [`Level`]s, as a [`Preconditioner`] ([`Multigrid`]).
//!
//! A level owns its operator `A_l`, its smoother and its transfers to the next (coarser) level; the library owns the
//! cycle and its work vectors. Geometric multigrid on grids (coarsening, full weighting, interpolation,
//! rediscretization, smoothers) is in `lamellar-pde`'s `mg`; any other hierarchy (an assembled Galerkin one, a
//! one-PE coarse level) implements [`Level`] the same way.
//!
//! # The cycle
//!
//! `z = V(r)` with `x_0 = 0` on every level (so `V` is a fixed linear map, [`Preconditioner::is_fixed`]):
//!
//! ```text
//! V_l(b): x = 0; smooth(b, x, pre, true); r = b - A_l x; b_{l+1} = restrict(r);
//!         x_{l+1} = V_{l+1}(b_{l+1}); x += prolong(x_{l+1}); smooth(b, x, post, false)
//! V_L(b): x = 0; smooth(b, x, coarse_sweeps, true)          (the coarsest level)
//! ```
//!
//! With [`MgOpts::hpd`] the cycle is declared Hermitian positive definite (for CG): that needs `pre == post`, each
//! level's post-smoother the adjoint of its pre-smoother (the `pre` flag lets a level reverse its sweep order, e.g.
//! black-red after red-black), Hermitian operators, and `R = c P^H`; the driver checks `pre == post` and the levels'
//! declared [`OpProps`], the rest is the levels' contract.
//!
//! # Collectives and errors
//!
//! Every [`Level`] method is collective over the level's PEs and must fail on all of them or none (all-or-none):
//! the driver adds no agreement of its own, so an [`Infallible`] hierarchy costs nothing
//! beyond the levels' own halo exchanges.

#![forbid(unsafe_code)]

use super::{DistOperator, OpProps, Preconditioner};
use crate::error::SolverError;
use crate::kernels::{Host, Kernels};
use crate::linear::LinearFailure;
use crate::scalar::Scalar;
use std::convert::Infallible;
use std::ops::Range;

/// One level of a multigrid hierarchy: its operator, smoother and transfers to the next (coarser) level. Object-safe
/// (the hierarchy holds `Box<dyn Level<S, Error = E>>`). Every method is collective over the level's PEs and
/// all-or-none on error.
pub trait Level<S: Scalar>: DistOperator {
    /// The level's error.
    type Error: std::error::Error + Send + Sync + 'static;
    /// `y = A_l x` on this PE's block.
    fn apply(&mut self, x: &[S], y: &mut [S]) -> Result<(), Self::Error>;
    /// `sweeps` smoothing sweeps for `A_l x = b`, updating `x` in place. `pre` is true before the coarse
    /// correction (and on the coarsest level), false after it: a level whose sweep has an order (Gauss-Seidel)
    /// reverses it after, so the cycle is symmetric.
    fn smooth(&mut self, b: &[S], x: &mut [S], sweeps: u32, pre: bool) -> Result<(), Self::Error>;
    /// `r_coarse = R r_fine` (this level to the next; `r_coarse.len() == self.coarse_len()`).
    fn restrict(&mut self, r_fine: &[S], r_coarse: &mut [S]) -> Result<(), Self::Error>;
    /// `x_fine += P e_coarse`.
    fn prolong_add(&mut self, e_coarse: &[S], x_fine: &mut [S]) -> Result<(), Self::Error>;
    /// This PE's length on the next level (0 on the coarsest).
    fn coarse_len(&self) -> usize;
    /// The level operator's properties (default [`OpProps::GENERAL`]); [`MgOpts::hpd`] needs every level Hermitian
    /// positive definite.
    fn properties(&self) -> OpProps {
        OpProps::GENERAL
    }
}

/// The levels of a hierarchy, finest first; the last is the coarsest.
pub struct Hierarchy<S: Scalar, E> {
    levels: Vec<Box<dyn Level<S, Error = E>>>,
}

impl<S: Scalar, E> std::fmt::Debug for Hierarchy<S, E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hierarchy")
            .field("levels", &self.levels.len())
            .finish()
    }
}

impl<S: Scalar, E: std::error::Error + Send + Sync + 'static> Hierarchy<S, E> {
    /// Finest first. Local checks: at least one level; each level's `coarse_len` is the next level's `local_len`, and
    /// the coarsest's is 0 (`InvalidInput` otherwise; the lengths are this PE's, so a caller building levels from a
    /// decomposition agrees the result, e.g. with [`agree_result`](crate::error::agree_result)).
    pub fn new(
        levels: Vec<Box<dyn Level<S, Error = E>>>,
    ) -> Result<Self, SolverError<Infallible, LinearFailure>> {
        if levels.is_empty() {
            return Err(SolverError::InvalidInput("multigrid: no levels"));
        }
        for w in levels.windows(2) {
            if w[0].coarse_len() != w[1].local_len() {
                return Err(SolverError::InvalidInput(
                    "multigrid: a level's coarse length is not the next level's length",
                ));
            }
        }
        if levels.last().map(|l| l.coarse_len()) != Some(0) {
            return Err(SolverError::InvalidInput(
                "multigrid: the coarsest level has a coarse length",
            ));
        }
        Ok(Self { levels })
    }
    /// The number of levels.
    pub fn len(&self) -> usize {
        self.levels.len()
    }
    /// Never empty ([`Self::new`] refuses no levels).
    pub fn is_empty(&self) -> bool {
        false
    }
    /// Level `l` (0 is the finest).
    pub fn level_mut(&mut self, l: usize) -> Option<&mut (dyn Level<S, Error = E> + 'static)> {
        Some(self.levels.get_mut(l)?.as_mut())
    }
}

/// Options of a [`Multigrid`] cycle.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct MgOpts {
    /// smoothing sweeps before the coarse correction (default 2)
    pub pre: u32,
    /// smoothing sweeps after it (default 2)
    pub post: u32,
    /// sweeps on the coarsest level, which is solved by smoothing alone (default 50)
    pub coarse_sweeps: u32,
    /// declare the cycle Hermitian positive definite (for CG; module documentation); default false
    pub hpd: bool,
}

impl Default for MgOpts {
    fn default() -> Self {
        Self {
            pre: 2,
            post: 2,
            coarse_sweeps: 50,
            hpd: false,
        }
    }
}

impl MgOpts {
    /// Set the pre- and post-smoothing sweeps.
    #[must_use]
    pub fn with_sweeps(mut self, pre: u32, post: u32) -> Self {
        self.pre = pre;
        self.post = post;
        self
    }
    /// Set [`Self::coarse_sweeps`].
    #[must_use]
    pub fn with_coarse_sweeps(mut self, v: u32) -> Self {
        self.coarse_sweeps = v;
        self
    }
    /// Set [`Self::hpd`].
    #[must_use]
    pub fn with_hpd(mut self, v: bool) -> Self {
        self.hpd = v;
        self
    }
}

/// Cycles applied, for the logs (identical on every PE).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct MgCounts {
    /// V-cycles
    pub cycles: u64,
    /// smoothing calls, per level (finest first)
    pub smooths: Vec<u64>,
}

/// The V-cycle preconditioner over a [`Hierarchy`] (owned, with its work vectors).
#[derive(Debug)]
pub struct Multigrid<S: Scalar, E> {
    h: Hierarchy<S, E>,
    opts: MgOpts,
    // per level: right-hand side, iterate, residual (the finest level's b and x are the caller's r and z)
    b: Vec<Vec<S>>,
    x: Vec<Vec<S>>,
    r: Vec<Vec<S>>,
    n: u64,
    range: Range<u64>,
    counts: MgCounts,
}

impl<S: Scalar, E: std::error::Error + Send + Sync + 'static> Multigrid<S, E> {
    /// The cycle over `h`. Local checks: with `opts.hpd`, `pre == post` and every level declared Hermitian positive
    /// definite (`InvalidInput` otherwise).
    pub fn new(
        h: Hierarchy<S, E>,
        opts: MgOpts,
    ) -> Result<Self, SolverError<Infallible, LinearFailure>> {
        if opts.hpd {
            if opts.pre != opts.post {
                return Err(SolverError::InvalidInput(
                    "multigrid: an HPD cycle needs pre == post sweeps",
                ));
            }
            if !h.levels.iter().all(|l| {
                let p = l.properties();
                p.hermitian && p.positive_definite
            }) {
                return Err(SolverError::InvalidInput(
                    "multigrid: an HPD cycle needs Hermitian positive definite levels",
                ));
            }
        }
        let nl = h.levels.len();
        let len = |l: usize| h.levels[l].local_len();
        let b = (0..nl)
            .map(|l| {
                if l == 0 {
                    Vec::new()
                } else {
                    Host.alloc(len(l))
                }
            })
            .collect();
        let x = (0..nl)
            .map(|l| {
                if l == 0 {
                    Vec::new()
                } else {
                    Host.alloc(len(l))
                }
            })
            .collect();
        let r = (0..nl).map(|l| Host.alloc(len(l))).collect();
        let n = h.levels[0].global_len();
        let range = h.levels[0].local_range();
        Ok(Self {
            h,
            opts,
            b,
            x,
            r,
            n,
            range,
            counts: MgCounts {
                cycles: 0,
                smooths: vec![0; nl],
            },
        })
    }
    /// The counters so far.
    pub fn counts(&self) -> &MgCounts {
        &self.counts
    }
    /// The hierarchy.
    pub fn hierarchy_mut(&mut self) -> &mut Hierarchy<S, E> {
        &mut self.h
    }

    /// One V-cycle on level `l` from `x = 0`: `b` and `x` are level `l`'s.
    fn cycle(&mut self, l: usize, b: &[S], x: &mut [S]) -> Result<(), E> {
        let last = l + 1 == self.h.levels.len();
        Host.fill(x, S::zero(), false);
        if last {
            self.counts.smooths[l] += 1;
            return self.h.levels[l].smooth(b, x, self.opts.coarse_sweeps, true);
        }
        self.counts.smooths[l] += 1;
        self.h.levels[l].smooth(b, x, self.opts.pre, true)?;
        let mut r = std::mem::take(&mut self.r[l]);
        let mut bc = std::mem::take(&mut self.b[l + 1]);
        let mut xc = std::mem::take(&mut self.x[l + 1]);
        let res = (|| {
            self.h.levels[l].apply(x, &mut r)?;
            Host.rsub(b, &mut r, false);
            self.h.levels[l].restrict(&r, &mut bc)?;
            self.cycle(l + 1, &bc, &mut xc)?;
            self.h.levels[l].prolong_add(&xc, x)?;
            self.counts.smooths[l] += 1;
            self.h.levels[l].smooth(b, x, self.opts.post, false)
        })();
        self.r[l] = r;
        self.b[l + 1] = bc;
        self.x[l + 1] = xc;
        res
    }
}

impl<S: Scalar, E> DistOperator for Multigrid<S, E> {
    fn global_len(&self) -> u64 {
        self.n
    }
    fn local_range(&self) -> Range<u64> {
        self.range.clone()
    }
}

impl<S: Scalar, E: std::error::Error + Send + Sync + 'static> Preconditioner<S>
    for Multigrid<S, E>
{
    type Error = E;
    /// One V-cycle from `z = 0`.
    fn apply_inv(&mut self, r: &[S], z: &mut [S]) -> Result<(), E> {
        self.counts.cycles += 1;
        self.cycle(0, r, z)
    }
    fn is_hpd(&self) -> bool {
        self.opts.hpd
    }
}
