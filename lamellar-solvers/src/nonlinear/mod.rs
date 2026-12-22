//! Inexact Newton-Krylov for `F(u) = 0` on a distributed vector ([`newton_krylov`]), and parameter continuation
//! ([`continuation()`]).
//!
//! # Problems
//!
//! A [`NonlinearProblem<S>`] gives the residual `F(u)`, a linearization at `u` (it keeps whatever `J(u)` needs: its
//! state, not a borrow), the Jacobian product and an optional pointwise projection. [`Jacobian`] views a problem as a
//! [`LinearOperator`] (pass `Jacobian(&mut p)`, for example to build a preconditioner).
//!
//! # The iteration
//!
//! From `u_0`: `F_0 = F(u_0)`; stop when `|F_k| <= max(rtol |F_0|, atol)`. Iteration `k`: linearize at `u_k`, (re)build
//! the preconditioner every `precond_lag` iterations through the caller's `precond` closure (which owns its
//! result; a set-up error is typed as a preconditioner error), solve `J s = -F_k` to the forcing term `eta_k` from
//! `s = 0` (an inner solve that stops at its iteration limit is accepted: inexact Newton, and `eta_k` is then the
//! achieved relative residual, at most 1, in the tests below and in the forcing history), then the globalization:
//!
//! - [`Globalization::None`]: `u_{k+1} = u_k + s`.
//! - [`Globalization::Backtracking`]: `lambda = 1, 1/2, 1/4, ...` until `|F(u_k + lambda s)| <= (1 - c lambda (1 -
//!   eta_k)) |F_k|` (the inexact-Newton sufficient decrease); a step below `min_step` fails with
//!   [`NewtonFailure::LineSearch`].
//! - [`Globalization::Nonmonotone`]: the same test against the largest `|F|` of the last `window` iterates (Grippo,
//!   Lampariello and Lucidi), which lets degenerate problems take a full step that increases `|F|` for a while.
//!
//! Forcing terms ([`Forcing`]): a constant, or Eisenstat-Walker choice 2, `eta_k = gamma (|F_k| / |F_{k-1}|)^alpha`
//! with the safeguard `eta_k <- max(eta_k, gamma eta_{k-1}^alpha)` when `gamma eta_{k-1}^alpha > 0.1`, the cap
//! `eta_max`, and the final-step safeguard `eta_k <- max(eta_k, target / (2 |F_k|))` (do not oversolve once `|F|` is
//! close to the target); `eta_0` is the first.
//!
//! Jacobian ([`JacobianMode`]): the problem's [`NonlinearProblem::apply_jacobian`], or the finite difference
//! `J v ~ (F(u + h v) - F(u)) / h` with `h = eps (1 + |u|) / |v|` (JFNK; one more residual evaluation and one
//! all-reduce per product, and one more vector). The finite-difference product is not symmetric to rounding: a
//! problem that declares an SPD Jacobian ([`NonlinearProblem::jacobian_properties`]) and solves it with
//! [`Method::Cg`] under JFNK can stop with `Indefinite`; use GMRES (the default) or declare the properties of the
//! product.
//!
//! # Resume and determinism
//!
//! The iterate after outer iteration `k` depends only on `u_k`, `k`, the counters and the options, so a run resumed
//! from a [`NewtonCursor`] with the saved `u` and [`NewtonCounts`] continues bitwise (tier 1) when the
//! preconditioner is rebuilt every iteration (`precond_lag = 1`, the default); with a lag, a resume rebuilds it at
//! the resumed iterate (tier 2). [`NewtonCounts::to_state`] and [`parse_state`] give checkpoint entries.
//!
//! # Memory
//!
//! `u`, `F`, the step `s`, a trial vector and a trial residual (5 local-length vectors) plus the inner solver's; JFNK
//! adds 2 (the shifted point and its residual).

#![forbid(unsafe_code)]

pub mod continuation;

use crate::CallbackError;
use crate::comm::{Comm, CommError, ReduceOp};
use crate::error::{SolverError, agree, fallible};
use crate::kernels::{Host, Kernels};
use crate::layout::{DistOperator, agree_entry};
use crate::linear::{
    ApplyError, LinearError, LinearFailure, LinearOperator, LinearOpts, LinearSolver, Method,
    OpProps, Preconditioner,
};
use crate::outcome::{Outcome, Start};
use crate::scalar::Scalar;
use std::cell::RefCell;
use std::convert::Infallible;
use std::ops::Range;
use std::time::Instant;

pub use continuation::{
    ContCounts, ContCursor, ContResult, ContStats, ContStep, ContinuationOpts, ParamProblem,
    Predictor, continuation,
};

/// `F(u) = 0` on a distributed vector. The problem keeps its linearization state.
pub trait NonlinearProblem<S: Scalar>: DistOperator {
    /// The problem's error ([`Infallible`] skips the per-call agreement).
    type Error: std::error::Error + Send + Sync + 'static;
    /// `f = F(u)`. **Collective.**
    fn residual(&mut self, u: &[S], f: &mut [S]) -> Result<(), Self::Error>;
    /// Linearize at `u`: store what `J(u)` needs (for a monotone scheme, pick an element of the generalized
    /// Jacobian). **Collective.**
    fn linearize(&mut self, u: &[S]) -> Result<(), Self::Error>;
    /// `y = J(u) x` at the last linearization. **Collective.**
    fn apply_jacobian(&mut self, x: &[S], y: &mut [S]) -> Result<(), Self::Error>;
    /// An optional pointwise projection after a step (local; not for a non-local projection). Default: none.
    fn project(&mut self, u: &mut [S]) -> Result<(), Self::Error> {
        let _ = u;
        Ok(())
    }
    /// The Jacobian's declared properties (they choose what the inner method may assume). Default: general.
    fn jacobian_properties(&self) -> OpProps {
        OpProps::GENERAL
    }
    /// The Jacobian's diagonal on this PE (for Jacobi and the nonlinear Jacobi presmoother). Default: `None`.
    fn jacobian_diagonal(&self, d: &mut [S]) -> Option<()> {
        let _ = d;
        None
    }
}

impl<S: Scalar, P: NonlinearProblem<S> + ?Sized> NonlinearProblem<S> for &mut P {
    type Error = P::Error;
    fn residual(&mut self, u: &[S], f: &mut [S]) -> Result<(), Self::Error> {
        (**self).residual(u, f)
    }
    fn linearize(&mut self, u: &[S]) -> Result<(), Self::Error> {
        (**self).linearize(u)
    }
    fn apply_jacobian(&mut self, x: &[S], y: &mut [S]) -> Result<(), Self::Error> {
        (**self).apply_jacobian(x, y)
    }
    fn project(&mut self, u: &mut [S]) -> Result<(), Self::Error> {
        (**self).project(u)
    }
    fn jacobian_properties(&self) -> OpProps {
        (**self).jacobian_properties()
    }
    fn jacobian_diagonal(&self, d: &mut [S]) -> Option<()> {
        (**self).jacobian_diagonal(d)
    }
}

/// A problem's Jacobian (at its last linearization) as a [`LinearOperator`]. By value: pass `Jacobian(&mut p)`.
#[derive(Debug)]
pub struct Jacobian<P>(pub P);

impl<P: DistOperator> DistOperator for Jacobian<P> {
    fn global_len(&self) -> u64 {
        self.0.global_len()
    }
    fn local_range(&self) -> Range<u64> {
        self.0.local_range()
    }
    fn identity_entries(&self) -> Vec<(String, String)> {
        self.0.identity_entries()
    }
}

impl<S: Scalar, P: NonlinearProblem<S>> LinearOperator<S> for Jacobian<P> {
    type Error = P::Error;
    fn apply(&mut self, x: &[S], y: &mut [S]) -> Result<(), Self::Error> {
        self.0.apply_jacobian(x, y)
    }
    fn properties(&self) -> OpProps {
        self.0.jacobian_properties()
    }
    fn diagonal(&self, d: &mut [S]) -> Option<()> {
        self.0.jacobian_diagonal(d)
    }
}

/// The forcing term `eta_k` (the inner relative tolerance).
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum Forcing {
    /// `eta_k = eta`.
    Constant(f64),
    /// Eisenstat-Walker choice 2 with safeguards (module documentation).
    EisenstatWalker {
        /// the first forcing term (default 1e-4)
        eta0: f64,
        /// default 0.9
        gamma: f64,
        /// default 2
        alpha: f64,
        /// the cap (default 0.9)
        eta_max: f64,
    },
}

impl Forcing {
    /// Eisenstat-Walker with the defaults `eta0 = 1e-4, gamma = 0.9, alpha = 2, eta_max = 0.9`.
    pub const EW: Forcing = Forcing::EisenstatWalker {
        eta0: 1e-4,
        gamma: 0.9,
        alpha: 2.0,
        eta_max: 0.9,
    };
}

/// The globalization of a Newton step.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum Globalization {
    /// The full step.
    None,
    /// Backtracking by halving with the sufficient-decrease constant `c`; fail below `min_step`.
    Backtracking {
        /// default 1e-4
        c: f64,
        /// default 1e-8
        min_step: f64,
    },
    /// Backtracking against the largest `|F|` of the last `window` iterates.
    Nonmonotone {
        /// iterates in the reference (>= 1; 1 is [`Globalization::Backtracking`])
        window: usize,
        /// default 1e-4
        c: f64,
        /// default 1e-8
        min_step: f64,
    },
}

impl Globalization {
    /// Backtracking with `c = 1e-4`, `min_step = 1e-8`.
    pub const BACKTRACKING: Globalization = Globalization::Backtracking {
        c: 1e-4,
        min_step: 1e-8,
    };
}

/// How the Jacobian product is formed.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum JacobianMode {
    /// [`NonlinearProblem::apply_jacobian`].
    Problem,
    /// Finite differences of the residual with `h = eps (1 + |u|) / |v|` (JFNK); `eps` about `sqrt(machine eps)`.
    FiniteDifference {
        /// the relative difference step
        eps: f64,
    },
}

/// Options of [`newton_krylov`]. Build with [`NewtonOpts::new`] and the `with_*` builders.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct NewtonOpts {
    /// stop when `|F| <= max(rtol |F_0|, atol)` (default 1e-10)
    pub rtol: f64,
    /// default 0
    pub atol: f64,
    /// outer iterations (default 50)
    pub max_iters: u64,
    /// the forcing terms (default [`Forcing::EW`])
    pub forcing: Forcing,
    /// default [`Globalization::BACKTRACKING`]
    pub globalization: Globalization,
    /// default [`JacobianMode::Problem`]
    pub jacobian: JacobianMode,
    /// options of the inner solves (their `rtol` is replaced by the forcing term)
    pub inner: LinearOpts,
    /// the inner method (default GMRES)
    pub method: Method,
    /// rebuild the preconditioner every this many outer iterations (default 1)
    pub precond_lag: u64,
    /// nonlinear Jacobi sweeps `u <- u - F(u) / diag J(u)` before Newton (default 0; needs the Jacobian diagonal)
    pub presmooth: u32,
    /// use the rayon pool for the local kernels (never changes results). Off by default; enable inside `pool.install` (see `TsqrOpts::par`).
    pub par: bool,
}

impl Default for NewtonOpts {
    fn default() -> Self {
        Self {
            rtol: 1e-10,
            atol: 0.0,
            max_iters: 50,
            forcing: Forcing::EW,
            globalization: Globalization::BACKTRACKING,
            jacobian: JacobianMode::Problem,
            inner: LinearOpts::new(1e-4, 1000),
            method: Method::Gmres,
            precond_lag: 1,
            presmooth: 0,
            par: false,
        }
    }
}

impl NewtonOpts {
    /// Defaults with `rtol` and `max_iters`.
    #[must_use]
    pub fn new(rtol: f64, max_iters: u64) -> Self {
        Self {
            rtol,
            max_iters,
            ..Self::default()
        }
    }
    /// Set [`Self::atol`].
    #[must_use]
    pub fn with_atol(mut self, v: f64) -> Self {
        self.atol = v;
        self
    }
    /// Set [`Self::forcing`].
    #[must_use]
    pub fn with_forcing(mut self, v: Forcing) -> Self {
        self.forcing = v;
        self
    }
    /// Set [`Self::globalization`].
    #[must_use]
    pub fn with_globalization(mut self, v: Globalization) -> Self {
        self.globalization = v;
        self
    }
    /// Set [`Self::jacobian`].
    #[must_use]
    pub fn with_jacobian(mut self, v: JacobianMode) -> Self {
        self.jacobian = v;
        self
    }
    /// Set [`Self::inner`].
    #[must_use]
    pub fn with_inner(mut self, v: LinearOpts) -> Self {
        self.inner = v;
        self
    }
    /// Set [`Self::method`].
    #[must_use]
    pub fn with_method(mut self, v: Method) -> Self {
        self.method = v;
        self
    }
    /// Set [`Self::precond_lag`].
    #[must_use]
    pub fn with_precond_lag(mut self, v: u64) -> Self {
        self.precond_lag = v;
        self
    }
    /// Set [`Self::presmooth`].
    #[must_use]
    pub fn with_presmooth(mut self, v: u32) -> Self {
        self.presmooth = v;
        self
    }
    /// Set [`Self::par`].
    #[must_use]
    pub fn with_par(mut self, v: bool) -> Self {
        self.par = v;
        self
    }
    /// Check the options (local).
    pub fn validate(&self) -> Result<(), &'static str> {
        let fin = |x: f64| x.is_finite() && x >= 0.0;
        if !(fin(self.rtol) && fin(self.atol)) || (self.rtol == 0.0 && self.atol == 0.0) {
            return Err("rtol and atol must be finite, >= 0 and not both 0");
        }
        match self.forcing {
            Forcing::Constant(e) => {
                if !(e > 0.0 && e < 1.0) {
                    return Err("a constant forcing term must be in (0, 1)");
                }
            }
            Forcing::EisenstatWalker {
                eta0,
                gamma,
                alpha,
                eta_max,
            } => {
                if !(eta0 > 0.0 && eta0 < 1.0 && gamma > 0.0 && gamma <= 1.0)
                    || !(alpha > 1.0 && alpha <= 2.0 && eta_max > 0.0 && eta_max < 1.0)
                {
                    return Err(
                        "Eisenstat-Walker needs eta0, eta_max in (0, 1), gamma in (0, 1], alpha in (1, 2]",
                    );
                }
            }
        }
        match self.globalization {
            Globalization::None => {}
            Globalization::Backtracking { c, min_step }
            | Globalization::Nonmonotone { c, min_step, .. } => {
                if !(c > 0.0 && c < 1.0 && min_step > 0.0 && min_step < 1.0) {
                    return Err("line search needs c and min_step in (0, 1)");
                }
                if let Globalization::Nonmonotone { window: 0, .. } = self.globalization {
                    return Err("the nonmonotone window must be >= 1");
                }
            }
        }
        if let JacobianMode::FiniteDifference { eps } = self.jacobian
            && !(eps > 0.0 && eps < 1.0)
        {
            return Err("the finite-difference eps must be in (0, 1)");
        }
        if self.precond_lag == 0 {
            return Err("precond_lag must be >= 1");
        }
        self.inner.clone().with_rtol(0.5).validate()
    }
}

/// Numerical failures of Newton and continuation.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum NewtonFailure {
    /// `max_iters` outer iterations without convergence.
    NotConverged {
        /// outer iterations
        iters: u64,
        /// `|F|` at the end
        fnorm: f64,
    },
    /// The line search fell below `min_step` at outer iteration `iter`.
    LineSearch {
        /// the outer iteration
        iter: u64,
    },
    /// The inner linear solve of iteration `iter` failed (other than by its iteration limit).
    Inner {
        /// the outer iteration
        iter: u64,
        /// the inner failure
        failure: LinearFailure,
    },
    /// `|F|` became non-finite at iteration `iter`.
    NonFinite {
        /// the outer iteration
        iter: u64,
    },
    /// Continuation: the parameter step fell below `dt_min` at `t`.
    StepUnderflow {
        /// the last accepted parameter
        t: f64,
        /// the step that failed
        dt: f64,
    },
}

impl std::fmt::Display for NewtonFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NewtonFailure::NotConverged { iters, fnorm } => {
                write!(
                    f,
                    "not converged after {iters} iterations (|F| = {fnorm:e})"
                )
            }
            NewtonFailure::LineSearch { iter } => {
                write!(f, "line search failed at iteration {iter}")
            }
            NewtonFailure::Inner { iter, failure } => {
                write!(f, "iteration {iter}: inner solve: {failure}")
            }
            NewtonFailure::NonFinite { iter } => {
                write!(f, "non-finite residual at iteration {iter}")
            }
            NewtonFailure::StepUnderflow { t, dt } => {
                write!(f, "continuation step {dt:e} below dt_min at t = {t}")
            }
        }
    }
}

impl std::error::Error for NewtonFailure {}

/// The error of [`newton_krylov`] and [`continuation()`]: `A` the problem's, `M` the preconditioner's.
pub type NewtonError<A, M = Infallible> = SolverError<ApplyError<A, M>, NewtonFailure>;

/// Where a Newton run stands: after `iter` outer iterations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct NewtonCursor {
    /// outer iterations done
    pub iter: u64,
}

impl NewtonCursor {
    /// After `iter` iterations.
    #[must_use]
    pub fn new(iter: u64) -> Self {
        Self { iter }
    }
}

/// Deterministic counters of a Newton run (identical on every PE; checkpointed and restored exactly).
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct NewtonCounts {
    /// outer iterations
    pub iters: u64,
    /// `|F_k|`, `k = 0 ..= iters`
    pub fnorms: Vec<f64>,
    /// the forcing term of each iteration: the requested one, or the achieved relative residual (at most 1) of an
    /// inner solve that did not converge; the sufficient-decrease test and the Eisenstat-Walker history use it
    pub forcing: Vec<f64>,
    /// the accepted step length `lambda` of each iteration
    pub steps: Vec<f64>,
    /// inner iterations of each outer iteration
    pub inner_iters: Vec<u64>,
    /// residual evaluations (including line-search trials and finite differences)
    pub residual_evals: u64,
    /// Jacobian products by the inner solves
    pub jacobian_applies: u64,
    /// preconditioner builds
    pub precond_builds: u64,
}

fn hex_list(v: &[f64]) -> String {
    v.iter()
        .map(|x| format!("{:016x}", x.to_bits()))
        .collect::<Vec<_>>()
        .join(",")
}

fn parse_hex_list(s: &str) -> Result<Vec<f64>, &'static str> {
    if s.is_empty() {
        return Ok(Vec::new());
    }
    s.split(',')
        .map(|h| u64::from_str_radix(h, 16).map(f64::from_bits))
        .collect::<Result<_, _>>()
        .map_err(|_| "bad float list in Newton state")
}

impl NewtonCounts {
    /// Whether every field is bitwise equal.
    pub fn bitwise_eq(&self, o: &Self) -> bool {
        let eqf = |a: &[f64], b: &[f64]| {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits())
        };
        self.iters == o.iters
            && eqf(&self.fnorms, &o.fnorms)
            && eqf(&self.forcing, &o.forcing)
            && eqf(&self.steps, &o.steps)
            && self.inner_iters == o.inner_iters
            && self.residual_evals == o.residual_evals
            && self.jacobian_applies == o.jacobian_applies
            && self.precond_builds == o.precond_builds
    }

    /// The cursor and these counters as checkpoint state entries (keys `ncur_*`, `ncnt_*`; floats as hex).
    pub fn to_state(&self, cursor: &NewtonCursor) -> Vec<(String, String)> {
        vec![
            ("ncur_iter".into(), cursor.iter.to_string()),
            ("ncnt_iters".into(), self.iters.to_string()),
            ("ncnt_fnorms".into(), hex_list(&self.fnorms)),
            ("ncnt_forcing".into(), hex_list(&self.forcing)),
            ("ncnt_steps".into(), hex_list(&self.steps)),
            (
                "ncnt_inner".into(),
                self.inner_iters
                    .iter()
                    .map(u64::to_string)
                    .collect::<Vec<_>>()
                    .join(","),
            ),
            ("ncnt_res".into(), self.residual_evals.to_string()),
            ("ncnt_jac".into(), self.jacobian_applies.to_string()),
            ("ncnt_pc".into(), self.precond_builds.to_string()),
        ]
    }
}

/// The inverse of [`NewtonCounts::to_state`].
pub fn parse_state(
    state: &[(String, String)],
) -> Result<Start<NewtonCursor, NewtonCounts>, &'static str> {
    let get = |k: &str| {
        state
            .iter()
            .find(|(a, _)| a == k)
            .map(|(_, v)| v.as_str())
            .ok_or("missing Newton state entry")
    };
    let int = |k: &str| -> Result<u64, &'static str> {
        get(k)?.parse().map_err(|_| "bad integer in Newton state")
    };
    let inner = get("ncnt_inner")?;
    let inner_iters = if inner.is_empty() {
        Vec::new()
    } else {
        inner
            .split(',')
            .map(|s| s.parse().map_err(|_| "bad integer list in Newton state"))
            .collect::<Result<_, _>>()?
    };
    let counts = NewtonCounts {
        iters: int("ncnt_iters")?,
        fnorms: parse_hex_list(get("ncnt_fnorms")?)?,
        forcing: parse_hex_list(get("ncnt_forcing")?)?,
        steps: parse_hex_list(get("ncnt_steps")?)?,
        inner_iters,
        residual_evals: int("ncnt_res")?,
        jacobian_applies: int("ncnt_jac")?,
        precond_builds: int("ncnt_pc")?,
    };
    let cursor = NewtonCursor {
        iter: int("ncur_iter")?,
    };
    if counts.fnorms.len() as u64 != cursor.iter + 1 || counts.iters != cursor.iter {
        return Err("inconsistent Newton state");
    }
    Ok(Start::new(cursor, counts))
}

/// Seconds on this PE.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct NewtonTimings {
    /// residual evaluations
    pub residual: f64,
    /// linearizations and preconditioner builds
    pub setup: f64,
    /// inner solves
    pub solve: f64,
    /// the whole run
    pub total: f64,
}

/// Statistics of a Newton run.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct NewtonStats {
    /// deterministic counters
    pub counts: NewtonCounts,
    /// this PE's seconds
    pub timings: NewtonTimings,
}

/// The result of a converged run.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct NewtonResult {
    /// `|F|` at the end
    pub fnorm: f64,
    /// `|F_0|`
    pub fnorm0: f64,
    /// outer iterations
    pub iters: u64,
}

/// Passed to the step callback after every outer iteration.
#[derive(Debug)]
#[non_exhaustive]
pub struct NewtonStep<'a, S> {
    /// the cursor after the iteration
    pub cursor: NewtonCursor,
    /// this PE's block of the new iterate
    pub u: &'a [S],
    /// `|F|` at the new iterate
    pub fnorm: f64,
    /// the counters so far
    pub counts: &'a NewtonCounts,
}

// ------------------------------------------------------------------------------------------------ internals

/// A communicator shared by the driver and a finite-difference Jacobian: calls never overlap (the Jacobian's
/// reduction runs inside an operator call, between the solver's).
struct Shared<'a, 'b, C: ?Sized>(&'a RefCell<&'b mut C>);

impl<C: Comm + ?Sized> Comm for Shared<'_, '_, C> {
    fn rank(&self) -> usize {
        self.0.borrow().rank()
    }
    fn size(&self) -> usize {
        self.0.borrow().size()
    }
    fn allreduce_sum(&mut self, buf: &mut [f64]) -> Result<(), CommError> {
        self.0.borrow_mut().allreduce_sum(buf)
    }
    fn barrier(&mut self) -> Result<(), CommError> {
        self.0.borrow_mut().barrier()
    }
    fn allreduce_u64(&mut self, buf: &mut [u64], op: ReduceOp) -> Result<(), CommError> {
        self.0.borrow_mut().allreduce_u64(buf, op)
    }
}

/// The finite-difference Jacobian's error: the problem's, or the communicator's (for `|v|`).
#[derive(Debug)]
enum FdError<E> {
    Problem(E),
    Comm(CommError),
}

impl<E: std::fmt::Display> std::fmt::Display for FdError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FdError::Problem(e) => e.fmt(f),
            FdError::Comm(e) => e.fmt(f),
        }
    }
}

impl<E: std::error::Error> std::error::Error for FdError<E> {}

/// An operator that counts its products (the Jacobian products of an inner solve, also when it did not converge).
struct Counted<O> {
    op: O,
    applies: u64,
}

impl<O: DistOperator> DistOperator for Counted<O> {
    fn global_len(&self) -> u64 {
        self.op.global_len()
    }
    fn local_range(&self) -> Range<u64> {
        self.op.local_range()
    }
    fn identity_entries(&self) -> Vec<(String, String)> {
        self.op.identity_entries()
    }
}

impl<S: Scalar, O: LinearOperator<S>> LinearOperator<S> for Counted<O> {
    type Error = O::Error;
    fn apply(&mut self, x: &[S], y: &mut [S]) -> Result<(), Self::Error> {
        self.applies += 1;
        self.op.apply(x, y)
    }
    fn properties(&self) -> OpProps {
        self.op.properties()
    }
    fn diagonal(&self, d: &mut [S]) -> Option<()> {
        self.op.diagonal(d)
    }
}

struct FdJacobian<'a, 'c, 'd, S, P: ?Sized, C: ?Sized> {
    p: &'a mut P,
    comm: Shared<'c, 'd, C>,
    u: &'a [S],
    f0: &'a [S],
    shifted: &'a mut Vec<S>,
    unorm: f64,
    eps: f64,
    par: bool,
    evals: u64,
}

impl<S: Scalar, P: NonlinearProblem<S> + ?Sized, C: Comm + ?Sized> DistOperator
    for FdJacobian<'_, '_, '_, S, P, C>
{
    fn global_len(&self) -> u64 {
        self.p.global_len()
    }
    fn local_range(&self) -> Range<u64> {
        self.p.local_range()
    }
    fn identity_entries(&self) -> Vec<(String, String)> {
        self.p.identity_entries()
    }
}

impl<S: Scalar, P: NonlinearProblem<S> + ?Sized, C: Comm + ?Sized> LinearOperator<S>
    for FdJacobian<'_, '_, '_, S, P, C>
{
    type Error = FdError<P::Error>;
    fn apply(&mut self, x: &[S], y: &mut [S]) -> Result<(), Self::Error> {
        let k = Host;
        let mut nx = [k.local_norm2(x, self.par)];
        self.comm.allreduce_sum(&mut nx).map_err(FdError::Comm)?;
        let xn = nx[0].sqrt();
        if xn == 0.0 {
            k.fill(y, S::zero(), self.par);
            return Ok(());
        }
        let h = self.eps * (1.0 + self.unorm) / xn;
        k.copy(self.shifted, self.u, self.par);
        k.axpy(S::from_real(h), x, self.shifted, self.par);
        self.evals += 1;
        self.p.residual(self.shifted, y).map_err(FdError::Problem)?;
        // y = (F(u + h x) - F(u)) / h
        k.axpy(-S::one(), self.f0, y, self.par);
        k.scale_real(1.0 / h, y, self.par);
        Ok(())
    }
    fn properties(&self) -> OpProps {
        self.p.jacobian_properties()
    }
    fn diagonal(&self, d: &mut [S]) -> Option<()> {
        self.p.jacobian_diagonal(d)
    }
}

/// Map an inner error of the finite-difference path to the Newton error.
fn map_fd<E, M>(e: LinearError<FdError<E>, M>) -> SolverError<ApplyError<E, M>, LinearFailure> {
    match e {
        SolverError::Operator(ApplyError::Operator(FdError::Comm(c))) => SolverError::Comm(c),
        SolverError::Operator(ApplyError::Operator(FdError::Problem(e))) => {
            SolverError::Operator(ApplyError::Operator(e))
        }
        SolverError::Operator(ApplyError::Precond(m)) => {
            SolverError::Operator(ApplyError::Precond(m))
        }
        SolverError::InvalidOpts(s) => SolverError::InvalidOpts(s),
        SolverError::InvalidInput(s) => SolverError::InvalidInput(s),
        SolverError::Shape {
            what,
            expected,
            got,
        } => SolverError::Shape {
            what,
            expected,
            got,
        },
        SolverError::Callback(c) => SolverError::Callback(c),
        SolverError::Checkpoint(c) => SolverError::Checkpoint(c),
        SolverError::Comm(c) => SolverError::Comm(c),
        #[cfg(feature = "lamellar")]
        SolverError::Dist(d) => SolverError::Dist(d),
        SolverError::Unsupported(s) => SolverError::Unsupported(s),
        SolverError::Remote => SolverError::Remote,
        SolverError::Method(k) => SolverError::Method(k),
    }
}

/// `|x|` (one all-reduce).
fn norm<S: Scalar, C: Comm + ?Sized>(comm: &mut C, x: &[S], par: bool) -> Result<f64, CommError> {
    let mut b = [Host.local_norm2(x, par)];
    comm.allreduce_sum(&mut b)?;
    Ok(b[0].sqrt())
}

/// The forcing term of iteration `k` (`fk = |F_k|`), from the history.
fn forcing_term(f: Forcing, k: u64, fnorms: &[f64], forcing: &[f64], target: f64) -> f64 {
    match f {
        Forcing::Constant(e) => e,
        Forcing::EisenstatWalker {
            eta0,
            gamma,
            alpha,
            eta_max,
        } => {
            let ku = k as usize;
            if ku == 0 || ku >= fnorms.len() || forcing.len() < ku {
                return eta0;
            }
            let (fk, fp) = (fnorms[ku], fnorms[ku - 1]);
            let prev = forcing[ku - 1];
            let mut eta = gamma * (fk / fp).powf(alpha);
            let sg = gamma * prev.powf(alpha);
            if sg > 0.1 {
                eta = eta.max(sg);
            }
            eta = eta.min(eta_max);
            // do not oversolve near the target
            eta = eta.max(0.5 * target / fk);
            eta.min(eta_max)
        }
    }
}

/// Solve `F(u) = 0` from the initial guess in `u` (or resume from `start` with the saved iterate in `u`), calling
/// `precond(p)` to (re)build the preconditioner and `step(p, comm, step)` after every outer iteration.
/// **Collective.** See the [module documentation](self).
#[allow(clippy::too_many_arguments)]
pub fn newton_krylov<S, P, M, C>(
    p: &mut P,
    comm: &mut C,
    u: &mut [S],
    opts: &NewtonOpts,
    mut precond: impl FnMut(&mut P) -> Result<M, LinearError<P::Error, M::Error>>,
    start: Option<Start<NewtonCursor, NewtonCounts>>,
    mut step: impl FnMut(&mut P, &mut C, NewtonStep<'_, S>) -> Result<(), CallbackError>,
) -> Result<Outcome<NewtonResult, NewtonStats>, NewtonError<P::Error, M::Error>>
where
    S: Scalar,
    P: NonlinearProblem<S>,
    M: Preconditioner<S>,
    C: Comm + ?Sized,
{
    let t_start = Instant::now();
    let par = opts.par;
    let skip_p = !fallible::<P::Error>();
    let nl = p.local_len();
    let resumed = start.is_some();
    let local: Result<(), NewtonError<P::Error, M::Error>> = (|| {
        opts.validate().map_err(SolverError::InvalidOpts)?;
        if u.len() != nl {
            return Err(SolverError::Shape {
                what: "u",
                expected: nl as u64,
                got: u.len() as u64,
            });
        }
        if let Some(s) = &start
            && (s.counts.fnorms.len() as u64 != s.cursor.iter + 1
                || s.counts.iters != s.cursor.iter)
        {
            return Err(SolverError::InvalidInput(
                "the start counts do not fit the cursor",
            ));
        }
        if opts.presmooth > 0 {
            let mut d = vec![S::zero(); nl];
            if p.jacobian_diagonal(&mut d).is_none() {
                return Err(SolverError::Unsupported(
                    "presmooth needs the Jacobian diagonal",
                ));
            }
        }
        Ok(())
    })();
    let _ = agree_entry(comm, local, p)?;
    let k = Host;
    let op_err = |e: P::Error| -> NewtonError<P::Error, M::Error> {
        SolverError::Operator(ApplyError::Operator(e))
    };
    let inner_err = |iter: u64| {
        move |e: SolverError<ApplyError<P::Error, M::Error>, LinearFailure>| {
            e.map_method(|failure| NewtonFailure::Inner { iter, failure })
        }
    };
    let mut st = NewtonStats::default();
    let mut f = k.alloc(nl);
    let mut s = k.alloc(nl);
    let mut trial = k.alloc(nl);
    let mut ftrial = k.alloc(nl);
    let mut it0 = 0u64;
    let fnorm0;
    let mut fnorm;
    let tr = Instant::now();
    if let Some(sv) = start {
        it0 = sv.cursor.iter;
        st.counts = sv.counts;
        let r = p.residual(u, &mut f).map_err(op_err);
        agree(comm, r, skip_p)?;
        fnorm0 = st.counts.fnorms[0];
        fnorm = norm(comm, &f, par)?;
    } else {
        // nonlinear Jacobi presmoothing
        for _ in 0..opts.presmooth {
            let r = p.residual(u, &mut f).map_err(op_err);
            agree(comm, r, skip_p)?;
            st.counts.residual_evals += 1;
            let r = p.linearize(u).map_err(op_err);
            agree(comm, r, skip_p)?;
            let mut d = k.alloc(nl);
            let ok = p.jacobian_diagonal(&mut d).is_some()
                && d.iter().all(|v| v.is_finite() && v.abs2() > 0.0);
            agree(
                comm,
                if ok {
                    Ok(())
                } else {
                    Err(SolverError::InvalidInput(
                        "presmooth: a zero Jacobian diagonal",
                    ))
                },
                false,
            )?;
            for i in 0..nl {
                u[i] -= f[i] / d[i];
            }
            let r = p.project(u).map_err(op_err);
            agree(comm, r, skip_p)?;
        }
        let r = p.residual(u, &mut f).map_err(op_err);
        agree(comm, r, skip_p)?;
        st.counts.residual_evals += 1;
        fnorm = norm(comm, &f, par)?;
        fnorm0 = fnorm;
        st.counts.fnorms.push(fnorm);
    }
    st.timings.residual += tr.elapsed().as_secs_f64();
    if !fnorm.is_finite() {
        return Err(SolverError::Method(NewtonFailure::NonFinite { iter: it0 }));
    }
    let target = (opts.rtol * fnorm0).max(opts.atol);
    let mut solver =
        LinearSolver::new(opts.method, opts.inner.clone().with_rtol(0.5)).map_err(|e| {
            e.widen()
                .map_method(|failure| NewtonFailure::Inner { iter: 0, failure })
        })?;
    let mut m: Option<M> = None;
    let mut iter = it0;
    loop {
        if fnorm <= target {
            st.timings.total = t_start.elapsed().as_secs_f64();
            return Ok(Outcome::new(
                NewtonResult {
                    fnorm,
                    fnorm0,
                    iters: iter,
                },
                st,
                resumed,
            ));
        }
        if iter >= opts.max_iters {
            return Err(SolverError::Method(NewtonFailure::NotConverged {
                iters: iter,
                fnorm,
            }));
        }
        let tsu = Instant::now();
        let r = p.linearize(u).map_err(op_err);
        agree(comm, r, skip_p)?;
        if m.is_none() || iter.is_multiple_of(opts.precond_lag) {
            // the old preconditioner is dropped before the new one is built
            drop(m.take());
            let r = precond(p).map_err(inner_err(iter));
            m = Some(agree(comm, r, false)?);
            st.counts.precond_builds += 1;
        }
        st.timings.setup += tsu.elapsed().as_secs_f64();
        let Some(mm) = m.as_mut() else {
            return Err(SolverError::InvalidInput("preconditioner"));
        };
        let eta = forcing_term(
            opts.forcing,
            iter,
            &st.counts.fnorms,
            &st.counts.forcing,
            target,
        );
        solver.set_rtol(eta);
        // s solves J s = -F from s = 0 (rhs in ftrial)
        k.fill(&mut s, S::zero(), par);
        k.copy(&mut ftrial, &f, par);
        k.scale_real(-1.0, &mut ftrial, par);
        let ts = Instant::now();
        let (res, applies) = match opts.jacobian {
            JacobianMode::Problem => {
                let mut jac = Counted {
                    op: Jacobian(&mut *p),
                    applies: 0,
                };
                let r = solver.solve(&mut jac, mm, comm, &ftrial, &mut s);
                (r, jac.applies)
            }
            JacobianMode::FiniteDifference { eps } => {
                let unorm = norm(comm, u, par)?;
                let cell = RefCell::new(&mut *comm);
                let mut fd = FdJacobian {
                    p: &mut *p,
                    comm: Shared(&cell),
                    u,
                    f0: &f,
                    shifted: &mut trial,
                    unorm,
                    eps,
                    par,
                    evals: 0,
                };
                let mut sc = Shared(&cell);
                let r = solver
                    .solve(&mut fd, mm, &mut sc, &ftrial, &mut s)
                    .map_err(map_fd);
                // one residual evaluation per product
                st.counts.residual_evals += fd.evals;
                (r, fd.evals)
            }
        };
        st.timings.solve += ts.elapsed().as_secs_f64();
        // the forcing term the step satisfies: eta, or the achieved relative residual of an inner solve that did
        // not converge (inexact Newton: the step is used as it is), at most 1
        let (its, eta) = match res {
            Ok(o) => (o.stats.counts.iters, eta),
            Err(SolverError::Method(LinearFailure::NotConverged { iters, rel_res })) => {
                let achieved = if rel_res.is_finite() {
                    rel_res.max(eta).min(1.0)
                } else {
                    1.0
                };
                (iters, achieved)
            }
            Err(e) => return Err(inner_err(iter)(e)),
        };
        st.counts.inner_iters.push(its);
        st.counts.jacobian_applies += applies;
        st.counts.forcing.push(eta);
        // globalization
        let (window, c, min_step) = match opts.globalization {
            Globalization::None => (0, 0.0, 0.0),
            Globalization::Backtracking { c, min_step } => (1, c, min_step),
            Globalization::Nonmonotone {
                window,
                c,
                min_step,
            } => (window, c, min_step),
        };
        let reference = if window == 0 {
            f64::INFINITY
        } else {
            let h = &st.counts.fnorms;
            h[h.len().saturating_sub(window)..]
                .iter()
                .fold(0.0f64, |a, &b| a.max(b))
        };
        let mut lambda = 1.0f64;
        let tr = Instant::now();
        let fnew = loop {
            k.copy(&mut trial, u, par);
            k.axpy(S::from_real(lambda), &s, &mut trial, par);
            let r = p.project(&mut trial).map_err(op_err);
            agree(comm, r, skip_p)?;
            let r = p.residual(&trial, &mut ftrial).map_err(op_err);
            agree(comm, r, skip_p)?;
            st.counts.residual_evals += 1;
            let fn_ = norm(comm, &ftrial, par)?;
            if window == 0 {
                break fn_;
            }
            if fn_.is_finite() && fn_ <= (1.0 - c * lambda * (1.0 - eta)) * reference {
                break fn_;
            }
            lambda *= 0.5;
            if lambda < min_step {
                return Err(SolverError::Method(NewtonFailure::LineSearch { iter }));
            }
        };
        st.timings.residual += tr.elapsed().as_secs_f64();
        if !fnew.is_finite() {
            return Err(SolverError::Method(NewtonFailure::NonFinite {
                iter: iter + 1,
            }));
        }
        k.copy(u, &trial, par);
        std::mem::swap(&mut f, &mut ftrial);
        fnorm = fnew;
        iter += 1;
        st.counts.iters = iter;
        st.counts.fnorms.push(fnorm);
        st.counts.steps.push(lambda);
        let r = step(
            p,
            comm,
            NewtonStep {
                cursor: NewtonCursor { iter },
                u,
                fnorm,
                counts: &st.counts,
            },
        )
        .map_err(SolverError::Callback);
        agree(comm, r, false)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forcing_sequence_safeguards() {
        let f = Forcing::EW;
        // first term
        assert_eq!(forcing_term(f, 0, &[1.0], &[], 1e-10), 1e-4);
        // the plain choice-2 value when the safeguard is inactive: 0.9 * (0.1)^2 = 0.009
        let e = forcing_term(f, 1, &[1.0, 0.1], &[1e-4], 1e-12);
        assert_eq!(e.to_bits(), (0.9f64 * 0.1f64.powf(2.0)).to_bits());
        // safeguard: gamma eta_{k-1}^alpha = 0.9 * 0.5^2 = 0.225 > 0.1 dominates a fast decrease
        let e = forcing_term(f, 1, &[1.0, 1e-3], &[0.5], 1e-12);
        assert_eq!(e, 0.9 * 0.25);
        // cap and final-step safeguard
        let e = forcing_term(f, 1, &[1.0, 0.99], &[0.9], 1e-12);
        assert!(e <= 0.9);
        let e = forcing_term(f, 2, &[1.0, 1e-2, 1e-4], &[1e-4, 1e-4], 1e-5);
        assert!((e - 0.5 * 1e-5 / 1e-4).abs() < 1e-15);
    }

    #[test]
    fn state_round_trip() {
        let c = NewtonCounts {
            iters: 2,
            fnorms: vec![1.0, 0.1, 1e-3],
            forcing: vec![1e-4, 0.009],
            steps: vec![1.0, 0.5],
            inner_iters: vec![4, 7],
            residual_evals: 5,
            jacobian_applies: 11,
            precond_builds: 2,
        };
        let s = c.to_state(&NewtonCursor::new(2));
        let st = parse_state(&s).unwrap();
        assert!(st.counts.bitwise_eq(&c));
        assert_eq!(st.cursor.iter, 2);
    }
}
