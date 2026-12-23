//! Fixed-step time integrators for semi-discrete systems `du/dt = F_E(t, u) + F_I(t, u)`, and
//! [`compare`], which runs Crank-Nicolson and the Lanczos propagator ([`krylov::Evolver`](crate::krylov::Evolver))
//! side by side on one Hermitian operator.
//!
//! # Problems
//!
//! A [`SemiDiscrete<S>`] problem gives the explicit part `F_E` ([`SemiDiscrete::rhs_explicit`]) and, for implicit
//! schemes, the linear(ized) implicit operator `L(t, u)` ([`SemiDiscrete::implicit`]) with its affine part
//! `g(t, u)` ([`SemiDiscrete::implicit_affine`]): `F_I(t, u) = L(t, u) u + g(t, u)`. [`UnitaryProblem`] is the
//! Schrödinger form `du/dt = -i H u` of a Hermitian `H`.
//!
//! # The θ-method ([`Scheme::Theta`])
//!
//! One step from `t_n = n dt` (times are `n dt`, not accumulated):
//!
//! ```text
//! (I - θ dt L_{n+1}) u_{n+1} = u_n + (1 - θ) dt L_n u_n + dt F_E(t_n, u_n) + dt ((1 - θ) g_n + θ g_{n+1})
//! ```
//!
//! with `L_n = L(t_n, u_n)` and `L_{n+1} = L(t_{n+1}, u_n)` (linearly implicit for a nonlinear `L`). `θ = 1/2` is
//! Crank-Nicolson (second order; for `L = -i H` the Cayley transform, unitary up to the inner tolerance), `θ = 1`
//! backward Euler. The explicit part `F_E` is taken by forward Euler (an IMEX-Euler splitting), so with a nonzero
//! `F_E` the scheme is first order for every `θ`, Crank-Nicolson included; second order needs `F_E = 0` (put a
//! linear term into `L`, or use [`Scheme::Rk4`]). The system is solved by a reusable [`LinearSolver`] from the initial guess `u_n`, with the
//! caller's preconditioner for [`Integrator::theta_system`]. The method is the option's, or chosen from the
//! system's properties: CG for Hermitian positive definite, COCG for complex symmetric (CN for a real symmetric
//! `H`), GMRES otherwise.
//!
//! # Runge-Kutta 4 ([`Scheme::Rk4`])
//!
//! The classical four-stage method on `F(t, u) = F_E(t, u) + L(t, u) u + g(t, u)` (whichever parts the problem
//! has); explicit, fourth order. 6 vectors (4 stages, the stage point, a scratch).
//!
//! # Second-order problems ([`Scheme::Leapfrog`], [`Scheme::Newmark`])
//!
//! `u'' = -K u + f(t)` ([`SecondOrder`], identity mass), through [`Integrator::run_second_order`] with the state
//! `(u, v = u')`. Each step, with `a_n = f(t_n) - K u_n`:
//!
//! ```text
//! u~      = u_n + dt v_n + (1/2 - β) dt^2 a_n
//! u_{n+1} = u~                                     (β = 0), or the solution of (I + β dt^2 K) u = u~ + β dt^2 f_{n+1}
//! a_{n+1} = f(t_{n+1}) - K u_{n+1}
//! v_{n+1} = v_n + dt ((1 - γ) a_n + γ a_{n+1})
//! ```
//!
//! The acceleration is recomputed from the equilibrium `a = f - K u` (it equals the Newmark update up to the inner
//! tolerance), so the state is `(u, v)` and a resume is bitwise. [`Scheme::Leapfrog`] is `β = 0, γ = 1/2`
//! (Störmer-Verlet, one `K` product per step). With the monitor on, `monitor0` and `max_monitor_drift` track the energy
//! ([`Monitor::Energy`])
//! `E = (|v|^2 + <u, K u>) / 2` (for `f = 0`).
//!
//! # Output times and resume
//!
//! Every output time must be a multiple of `dt` (to `1e-9` relative); `out` is called at each, in order, and `ckpt`
//! after every step. The state after step `n` depends only on `u_n`, `n` and the options, so a run resumed from a
//! [`TimeCursor`] (with the saved `u` and [`TimeCounts`]) continues bitwise like an uninterrupted one (tier 1).
//! [`TimeCounts::to_state`] and [`parse_state`] turn the cursor and counters into checkpoint entries for
//! [`Checkpointer::write_blocks`](crate::checkpoint::Checkpointer::write_blocks).
//!
//! # Memory
//!
//! The θ-method holds `rhs`, plus a scratch only when the explicit part is nonzero (with a zero explicit part `L u`
//! is formed in `rhs`) and the affine vector `g` only for a problem with affine data, plus the inner solver's (CG /
//! COCG: 4, GMRES(m): `m + 2`). Crank-Nicolson on a linear problem: `u`, `rhs` and the inner solver's 4 (CG/COCG) =
//! 6 local-length vectors. RK4: 6 (above); Newmark: the state `(u, v)`, two accelerations, a scratch, and for
//! `β > 0` `rhs` (and `g` with forcing) plus the inner solver's.

#![forbid(unsafe_code)]

mod second;

pub use second::{SecondOrder, StiffnessOperator, TimeStep2};

use crate::comm::Comm;
use crate::error::{SolverError, agree, fallible};
use crate::kernels::{Host, Kernels};
use crate::krylov::{
    Evolver, HermitianOperator, KrylovCounts, KrylovFailure, KrylovOpts, KrylovStats,
};
use crate::layout::{DistOperator, agree_entry};
use crate::linear::{
    ApplyError, Identity, Jacobi, LinearFailure, LinearOperator, LinearOpts, LinearSolver, Method,
    Preconditioner, Shifted,
};
use crate::outcome::{Outcome, Start};
use crate::scalar::Scalar;
use crate::{CallbackError, c64};
use std::convert::Infallible;
use std::ops::Range;
use std::time::Instant;

/// `du/dt = F_E(t, u) + F_I(t, u)` on a distributed vector.
pub trait SemiDiscrete<S: Scalar>: DistOperator {
    /// The problem's error ([`Infallible`] skips the per-call agreement).
    type Error: std::error::Error + Send + Sync + 'static;
    /// `f = F_E(t, u)`. **Collective.**
    fn rhs_explicit(&mut self, t: f64, u: &[S], f: &mut [S]) -> Result<(), Self::Error>;
    /// `F_E` is identically zero (the integrator then skips [`Self::rhs_explicit`]). Default `false`.
    fn explicit_is_zero(&self) -> bool {
        false
    }
    /// The linear(ized) implicit operator `L(t, u)`, for implicit stages. `None` for an explicit-only problem.
    fn implicit(
        &mut self,
        t: f64,
        u: &[S],
    ) -> Option<&mut dyn LinearOperator<S, Error = Self::Error>> {
        let _ = (t, u);
        None
    }
    /// `g = g(t, u)`, the affine part of `F_I` (boundary data, sources). **Collective.** Default zero; the
    /// integrator calls it only if [`Self::has_implicit_affine`].
    fn implicit_affine(&mut self, t: f64, u: &[S], g: &mut [S]) -> Result<(), Self::Error> {
        let _ = (t, u);
        g.iter_mut().for_each(|v| *v = S::zero());
        Ok(())
    }
    /// Whether [`Self::implicit_affine`] is nonzero (default `false`; set it when overriding that method).
    fn has_implicit_affine(&self) -> bool {
        false
    }
}

/// The scheme of an [`Integrator`].
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum Scheme {
    /// The θ-method: `theta = 0.5` Crank-Nicolson, `1.0` backward Euler, `0.0` forward Euler.
    Theta {
        /// `θ` in `[0, 1]`
        theta: f64,
    },
    /// The classical explicit Runge-Kutta method of order 4 on `F = F_E + L u + g` (6 vectors).
    Rk4,
    /// Störmer-Verlet (velocity form, kick-drift-kick) for a [`SecondOrder`] problem: Newmark with `β = 0,
    /// γ = 1/2`; explicit, second order, symplectic. Through [`Integrator::run_second_order`].
    Leapfrog,
    /// Newmark for a [`SecondOrder`] problem; `β = 1/4, γ = 1/2` is the average acceleration (implicit,
    /// unconditionally stable, energy-conserving for linear `K`). Through [`Integrator::run_second_order`].
    Newmark {
        /// `β` in `[0, 1/2]`
        beta: f64,
        /// `γ` in `[1/2, 1]` (`1/2`: second order, no numerical damping)
        gamma: f64,
    },
}

/// The inner tolerance of an implicit step.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum InnerTol {
    /// `inner.rtol` as given.
    Fixed,
    /// `rtol = c dt^3` (Crank-Nicolson: below the local truncation error, so the inner solve does not waste
    /// iterations on accuracy the step does not have).
    StepScaled {
        /// the constant `c`
        c: f64,
    },
}

/// Options of an [`Integrator`].
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct TimeOpts {
    /// the scheme
    pub scheme: Scheme,
    /// the step
    pub dt: f64,
    /// options of the inner linear solves
    pub inner: LinearOpts,
    /// how the inner tolerance is set
    pub inner_rtol: InnerTol,
    /// the inner method; `None` (default) chooses from the system's properties (module documentation)
    pub method: Option<Method>,
    /// compute `|u|` after every step (one all-reduce) and track its drift in [`TimeCounts::max_monitor_drift`]
    /// ([`Monitor::Norm`]; the energy, [`Monitor::Energy`], for [`Integrator::run_second_order`])
    pub monitor_norm: bool,
    /// use the rayon pool for the local kernels (never changes results). Off by default; enable inside `pool.install` (see `TsqrOpts::par`).
    pub par: bool,
}

impl TimeOpts {
    /// `scheme` with step `dt`; inner solves to `rtol = 1e-12`, at most 1000 iterations; no norm monitor.
    #[must_use]
    pub fn new(scheme: Scheme, dt: f64) -> Self {
        Self {
            scheme,
            dt,
            inner: LinearOpts::new(1e-12, 1000),
            inner_rtol: InnerTol::Fixed,
            method: None,
            monitor_norm: false,
            par: false,
        }
    }
    /// Crank-Nicolson (`θ = 1/2`) with step `dt`.
    #[must_use]
    pub fn crank_nicolson(dt: f64) -> Self {
        Self::new(Scheme::Theta { theta: 0.5 }, dt)
    }
    /// The output times `0, t_end / n_out, ..., t_end` as exact multiples of `dt` (`k s dt` with `s` the whole number
    /// of steps per output), for [`Integrator::run`]. `InvalidInput`-style message if `t_end / n_out` is not a
    /// multiple of `dt` (to 1e-9 relative), or for a non-positive or non-finite `t_end`, or `n_out = 0`.
    pub fn output_times(&self, t_end: f64, n_out: usize) -> Result<Vec<f64>, &'static str> {
        if !(t_end.is_finite() && t_end > 0.0 && n_out > 0 && self.dt.is_finite() && self.dt > 0.0)
        {
            return Err("output_times needs t_end > 0, n_out > 0 and a positive dt");
        }
        let per = t_end / n_out as f64 / self.dt;
        if per.round() < 1.0 || (per - per.round()).abs() > 1e-9 * per {
            return Err("output_times: t_end / n_out must be a multiple of dt");
        }
        let s = per.round();
        Ok((0..=n_out).map(|k| s * k as f64 * self.dt).collect())
    }
    /// Set [`Self::inner`].
    #[must_use]
    pub fn with_inner(mut self, v: LinearOpts) -> Self {
        self.inner = v;
        self
    }
    /// Set [`Self::inner_rtol`].
    #[must_use]
    pub fn with_inner_rtol(mut self, v: InnerTol) -> Self {
        self.inner_rtol = v;
        self
    }
    /// Set [`Self::method`].
    #[must_use]
    pub fn with_method(mut self, v: Option<Method>) -> Self {
        self.method = v;
        self
    }
    /// Set [`Self::monitor_norm`].
    #[must_use]
    pub fn with_monitor_norm(mut self, v: bool) -> Self {
        self.monitor_norm = v;
        self
    }
    /// Set [`Self::par`] (also for the inner solves).
    #[must_use]
    pub fn with_par(mut self, v: bool) -> Self {
        self.par = v;
        self.inner.par = v;
        self
    }
    /// The inner relative tolerance this step size gives.
    pub fn inner_rtol_value(&self) -> f64 {
        match self.inner_rtol {
            InnerTol::Fixed => self.inner.rtol,
            InnerTol::StepScaled { c } => c * self.dt.powi(3),
        }
    }
    /// Check the options (local).
    pub fn validate(&self) -> Result<(), &'static str> {
        if !(self.dt.is_finite() && self.dt > 0.0) {
            return Err("dt must be finite and > 0");
        }
        match self.scheme {
            Scheme::Theta { theta } => {
                if !(0.0..=1.0).contains(&theta) {
                    return Err("theta must be in [0, 1]");
                }
            }
            Scheme::Rk4 | Scheme::Leapfrog => {}
            Scheme::Newmark { beta, gamma } => {
                if !((0.0..=0.5).contains(&beta) && (0.5..=1.0).contains(&gamma)) {
                    return Err("Newmark needs beta in [0, 1/2] and gamma in [1/2, 1]");
                }
            }
        }
        if let InnerTol::StepScaled { c } = self.inner_rtol
            && !(c.is_finite() && c > 0.0)
        {
            return Err("InnerTol::StepScaled needs a finite c > 0");
        }
        self.inner
            .clone()
            .with_rtol(self.inner_rtol_value())
            .validate()
    }
}

/// Numerical failures of the integrators.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum TimeFailure {
    /// The inner linear solve of step `step` failed.
    Inner {
        /// the step being taken (from `step` to `step + 1`)
        step: u64,
        /// the inner failure
        failure: LinearFailure,
    },
    /// The monitored quantity ([`Monitor`]) became non-finite after step `step`.
    NonFinite {
        /// the step reached
        step: u64,
    },
}

impl std::fmt::Display for TimeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TimeFailure::Inner { step, failure } => {
                write!(f, "step {step}: inner solve: {failure}")
            }
            TimeFailure::NonFinite { step } => write!(f, "non-finite state after step {step}"),
        }
    }
}

impl std::error::Error for TimeFailure {}

/// The error of the integrators: `A` the problem's error, `M` the preconditioner's.
pub type TimeError<A, M = Infallible> = SolverError<ApplyError<A, M>, TimeFailure>;

/// Where a fixed-step run stands: after step `step` (at `t = step * dt`), with `ti` the index of the next output
/// time not yet produced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct TimeCursor {
    /// steps taken
    pub step: u64,
    /// the next output not yet produced
    pub ti: usize,
}

impl TimeCursor {
    /// A cursor after `step` steps, with `ti` outputs produced.
    #[must_use]
    pub fn new(step: u64, ti: usize) -> Self {
        Self { step, ti }
    }
}

/// Deterministic counters of a run (identical on every PE; checkpointed and restored exactly).
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct TimeCounts {
    /// steps taken
    pub steps: u64,
    /// operator applications (explicit parts, `L u`, and the inner solves')
    pub applies: u64,
    /// inner iterations, summed over the steps
    pub inner_iters: u64,
    /// the largest inner iteration count of a step
    pub max_inner_iters: u64,
    /// what [`Self::monitor0`] and [`Self::max_monitor_drift`] track (`None`: the monitor is off)
    pub monitor: Option<Monitor>,
    /// the monitored quantity at the start: `|u|` ([`Monitor::Norm`]) or, for [`Integrator::run_second_order`],
    /// the energy `(|v|^2 + <u, K u>) / 2` ([`Monitor::Energy`])
    pub monitor0: Option<f64>,
    /// maximum over the steps of `|m - monitor0|` with `m` the monitored quantity, absolute (the relative drift is
    /// `max_monitor_drift / monitor0`)
    pub max_monitor_drift: f64,
}

/// What a run's monitor tracks ([`TimeCounts::monitor`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Monitor {
    /// the norm `|u|` (the first-order schemes; conserved by a unitary evolution)
    Norm,
    /// the energy `(|v|^2 + <u, K u>) / 2` ([`Integrator::run_second_order`]; conserved for `f = 0`)
    Energy,
}

impl Monitor {
    /// The name in checkpoint state (`norm`, `energy`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Norm => "norm",
            Self::Energy => "energy",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        match s {
            "norm" => Some(Self::Norm),
            "energy" => Some(Self::Energy),
            _ => None,
        }
    }
}

impl TimeCounts {
    /// Whether every field is bitwise equal.
    pub fn bitwise_eq(&self, o: &Self) -> bool {
        self.steps == o.steps
            && self.applies == o.applies
            && self.inner_iters == o.inner_iters
            && self.max_inner_iters == o.max_inner_iters
            && self.monitor == o.monitor
            && self.monitor0.map(f64::to_bits) == o.monitor0.map(f64::to_bits)
            && self.max_monitor_drift.to_bits() == o.max_monitor_drift.to_bits()
    }

    /// The cursor and these counters as checkpoint state entries (keys `tcur_*`, `tcnt_*`; floats as hex bit
    /// patterns), for [`Checkpointer::write_blocks`](crate::checkpoint::Checkpointer::write_blocks).
    pub fn to_state(&self, cursor: &TimeCursor) -> Vec<(String, String)> {
        let hex = |x: f64| format!("{:016x}", x.to_bits());
        vec![
            ("tcur_step".into(), cursor.step.to_string()),
            ("tcur_ti".into(), cursor.ti.to_string()),
            ("tcnt_steps".into(), self.steps.to_string()),
            ("tcnt_applies".into(), self.applies.to_string()),
            ("tcnt_inner_iters".into(), self.inner_iters.to_string()),
            (
                "tcnt_max_inner_iters".into(),
                self.max_inner_iters.to_string(),
            ),
            (
                "tcnt_monitor".into(),
                self.monitor.map_or("none", Monitor::as_str).into(),
            ),
            (
                "tcnt_monitor0".into(),
                self.monitor0.map_or_else(|| "none".to_string(), hex),
            ),
            ("tcnt_max_monitor_drift".into(), hex(self.max_monitor_drift)),
        ]
    }
}

/// The inverse of [`TimeCounts::to_state`]: the start of a resumed run.
///
/// State written before the monitor fields were renamed (keys `tcnt_norm0`, `tcnt_max_norm_drift`, no
/// `tcnt_monitor`) is still read; its [`TimeCounts::monitor`] is `None` until the resumed run, which sets it from
/// its options and scheme.
pub fn parse_state(
    state: &[(String, String)],
) -> Result<Start<TimeCursor, TimeCounts>, &'static str> {
    let get = |k: &str| {
        state
            .iter()
            .find(|(a, _)| a == k)
            .map(|(_, v)| v.as_str())
            .ok_or("missing time state entry")
    };
    let int = |k: &str| -> Result<u64, &'static str> {
        get(k)?.parse().map_err(|_| "bad integer in time state")
    };
    let flt = |s: &str| -> Result<f64, &'static str> {
        u64::from_str_radix(s, 16)
            .map(f64::from_bits)
            .map_err(|_| "bad float in time state")
    };
    let cursor = TimeCursor {
        step: int("tcur_step")?,
        ti: usize::try_from(int("tcur_ti")?).map_err(|_| "bad cursor")?,
    };
    let opt = |k: &str| state.iter().find(|(a, _)| a == k).map(|(_, v)| v.as_str());
    // the keys before the monitor rename are read too
    let n0 = opt("tcnt_monitor0").map_or_else(|| get("tcnt_norm0"), Ok)?;
    let drift = opt("tcnt_max_monitor_drift").map_or_else(|| get("tcnt_max_norm_drift"), Ok)?;
    let monitor = match opt("tcnt_monitor") {
        None | Some("none") => None,
        Some(m) => Some(Monitor::parse(m).ok_or("bad monitor in time state")?),
    };
    let counts = TimeCounts {
        steps: int("tcnt_steps")?,
        applies: int("tcnt_applies")?,
        inner_iters: int("tcnt_inner_iters")?,
        max_inner_iters: int("tcnt_max_inner_iters")?,
        monitor,
        monitor0: if n0 == "none" { None } else { Some(flt(n0)?) },
        max_monitor_drift: flt(drift)?,
    };
    Ok(Start::new(cursor, counts))
}

/// Seconds on this PE.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct TimeTimings {
    /// explicit parts and `L u` products
    pub rhs: f64,
    /// inner solves
    pub solve: f64,
    /// callbacks
    pub callbacks: f64,
    /// the whole run
    pub total: f64,
}

/// Statistics of a run.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct TimeStats {
    /// deterministic counters
    pub counts: TimeCounts,
    /// this PE's seconds
    pub timings: TimeTimings,
}

/// Passed to the checkpoint callback after every step.
#[derive(Debug)]
#[non_exhaustive]
pub struct TimeStep<'a, S> {
    /// the cursor after the step
    pub cursor: TimeCursor,
    /// `t = cursor.step * dt`
    pub t: f64,
    /// this PE's block of `u`
    pub u: &'a [S],
    /// the statistics so far
    pub stats: &'a TimeStats,
}

/// A fixed-step integrator: owns the step vectors and the inner [`LinearSolver`] workspace.
#[derive(Debug)]
pub struct Integrator<S: Scalar> {
    opts: TimeOpts,
    n: usize,
    solver: Option<LinearSolver<S>>,
    rhs: Vec<S>,
    tmp: Vec<S>,
    g: Vec<S>,
    /// RK4 stages; second-order schemes: the acceleration and its new value
    stages: Vec<Vec<S>>,
}

impl<S: Scalar> Integrator<S> {
    /// An integrator for vectors of `local_len` elements (local; the options are checked).
    pub fn new(
        opts: TimeOpts,
        local_len: usize,
    ) -> Result<Self, SolverError<Infallible, TimeFailure>> {
        opts.validate().map_err(SolverError::InvalidOpts)?;
        Ok(Self {
            opts,
            n: local_len,
            solver: None,
            rhs: Vec::new(),
            tmp: Vec::new(),
            g: Vec::new(),
            stages: Vec::new(),
        })
    }

    /// The options.
    pub fn opts(&self) -> &TimeOpts {
        &self.opts
    }

    /// The step's system matrix `I - θ dt L` for an implicit operator `l` (to build a preconditioner, for example
    /// `Jacobi::new(&integrator.theta_system(&mut l))`).
    pub fn theta_system<L: LinearOperator<S>>(&self, l: L) -> Shifted<S, L> {
        let theta = match self.opts.scheme {
            Scheme::Theta { theta } => theta,
            _ => 0.0,
        };
        Shifted::new(l, S::from_real(-theta * self.opts.dt), S::one())
    }

    /// The Newmark step's system matrix `I + β dt^2 K` for a stiffness operator `k` (to build a preconditioner;
    /// [`StiffnessOperator`] views a [`SecondOrder`] problem's `K` as an operator).
    pub fn newmark_system<K: LinearOperator<S>>(&self, k: K) -> Shifted<S, K> {
        let beta = match self.opts.scheme {
            Scheme::Newmark { beta, .. } => beta,
            _ => 0.0,
        };
        Shifted::new(
            k,
            S::from_real(beta * self.opts.dt * self.opts.dt),
            S::one(),
        )
    }

    /// Integrate `u` (this PE's block at `t = 0`, or at the start cursor) to the output `times`, calling
    /// `out(p, comm, t, u)` at each and `ckpt(p, comm, step)` after every step. **Collective.** See the
    /// [module documentation](self).
    ///
    /// Each `ckpt` call is agreed (one all-reduce per step, so that a failure on one PE reaches every PE); each
    /// `out` call likewise, at the output times only. [`Self::run`] has no `ckpt` and no per-step agreement.
    #[allow(clippy::too_many_arguments)]
    pub fn run_resumable<P, M, C>(
        &mut self,
        p: &mut P,
        m: &mut M,
        comm: &mut C,
        u: &mut [S],
        times: &[f64],
        start: Option<Start<TimeCursor, TimeCounts>>,
        out: impl FnMut(&mut P, &mut C, f64, &[S]) -> Result<(), CallbackError>,
        ckpt: impl FnMut(&mut P, &mut C, TimeStep<'_, S>) -> Result<(), CallbackError>,
    ) -> Result<Outcome<TimeCursor, TimeStats>, TimeError<P::Error, M::Error>>
    where
        P: SemiDiscrete<S>,
        M: Preconditioner<S> + ?Sized,
        C: Comm + ?Sized,
    {
        self.run_first(p, m, comm, u, times, start, out, Some(ckpt))
    }

    /// The first-order loop; `ckpt = None` skips the callback and its per-step agreement.
    #[allow(clippy::too_many_arguments)]
    fn run_first<P, M, C, K>(
        &mut self,
        p: &mut P,
        m: &mut M,
        comm: &mut C,
        u: &mut [S],
        times: &[f64],
        start: Option<Start<TimeCursor, TimeCounts>>,
        mut out: impl FnMut(&mut P, &mut C, f64, &[S]) -> Result<(), CallbackError>,
        mut ckpt: Option<K>,
    ) -> Result<Outcome<TimeCursor, TimeStats>, TimeError<P::Error, M::Error>>
    where
        P: SemiDiscrete<S>,
        M: Preconditioner<S> + ?Sized,
        C: Comm + ?Sized,
        K: FnMut(&mut P, &mut C, TimeStep<'_, S>) -> Result<(), CallbackError>,
    {
        let t_start = Instant::now();
        let opts = self.opts.clone();
        let (dt, par) = (opts.dt, opts.par);
        let theta = match opts.scheme {
            Scheme::Theta { theta } => Some(theta),
            _ => None,
        };
        let skip_p = !fallible::<P::Error>();
        let nl = p.local_len();
        let resumed = start.is_some();
        // the step of every output time
        let mut out_steps = Vec::new();
        let local: Result<(), TimeError<P::Error, M::Error>> = (|| {
            opts.validate().map_err(SolverError::InvalidOpts)?;
            for (what, len) in [("u", u.len()), ("integrator length", self.n)] {
                if len != nl {
                    return Err(SolverError::Shape {
                        what,
                        expected: nl as u64,
                        got: len as u64,
                    });
                }
            }
            if m.local_range() != p.local_range() || m.global_len() != p.global_len() {
                return Err(SolverError::Shape {
                    what: "preconditioner layout",
                    expected: p.local_range().start,
                    got: m.local_range().start,
                });
            }
            out_steps = output_steps(times, dt, start.as_ref().map(|s| &s.cursor))?;
            match opts.scheme {
                Scheme::Theta { .. } => {
                    if p.implicit(0.0, u).is_none() {
                        return Err(SolverError::InvalidInput(
                            "the θ-method needs the problem's implicit operator",
                        ));
                    }
                }
                Scheme::Rk4 => {}
                _ => {
                    return Err(SolverError::InvalidInput(
                        "a second-order scheme runs through run_second_order",
                    ));
                }
            }
            Ok(())
        })();
        let _ = agree_entry(comm, local, p)?;
        let k = Host;
        // workspace: rhs always; tmp only for an explicit part or RK4 (with a zero explicit part the θ-method forms
        // L u in rhs); g only with affine data
        let need_tmp = theta.is_none() || !p.explicit_is_zero();
        for (v, need) in [
            (&mut self.rhs, true),
            (&mut self.tmp, need_tmp),
            (&mut self.g, p.has_implicit_affine()),
        ] {
            if need && v.len() != nl {
                *v = k.alloc(nl);
            }
        }
        if theta.is_none() {
            self.stages.resize_with(4, Vec::new);
            for v in &mut self.stages {
                if v.len() != nl {
                    *v = k.alloc(nl);
                }
            }
        }
        let mut st = TimeStats::default();
        let (mut step, mut ti) = (0u64, 0usize);
        if let Some(s) = start {
            step = s.cursor.step;
            ti = s.cursor.ti;
            st.counts = s.counts;
        }
        let norm = |comm: &mut C, u: &[S]| -> Result<f64, crate::comm::CommError> {
            let mut b = [k.local_norm2(u, par)];
            comm.allreduce_sum(&mut b)?;
            Ok(b[0].sqrt())
        };
        if opts.monitor_norm {
            st.counts.monitor = Some(Monitor::Norm);
            if st.counts.monitor0.is_none() {
                st.counts.monitor0 = Some(norm(comm, u)?);
            }
        }
        let callback = |r: Result<(), CallbackError>| -> Result<(), TimeError<P::Error, M::Error>> {
            r.map_err(SolverError::Callback)
        };
        // outputs due at the current step (a fresh run: those at t = 0)
        while ti < times.len() && out_steps[ti] == step {
            let t0 = Instant::now();
            let r = out(p, comm, times[ti], u);
            agree(comm, callback(r), false)?;
            st.timings.callbacks += t0.elapsed().as_secs_f64();
            ti += 1;
        }
        let op_err = |e: P::Error| -> TimeError<P::Error, M::Error> {
            SolverError::Operator(ApplyError::Operator(e))
        };
        while ti < times.len() {
            if let Some(theta) = theta {
                let (t0, t1) = (step as f64 * dt, (step + 1) as f64 * dt);
                let tr = Instant::now();
                // rhs = u_n + (1 - θ) dt L_n u_n + dt F_E + dt ((1 - θ) g_n + θ g_{n+1})
                if theta < 1.0 {
                    // L u into rhs (zero explicit part) or tmp; then u + c L u, the same expression either way
                    let lu = if need_tmp {
                        &mut self.tmp
                    } else {
                        &mut self.rhs
                    };
                    let r = match p.implicit(t0, u) {
                        Some(l) => l.apply(u, lu).map_err(op_err),
                        None => Err(SolverError::InvalidInput("implicit operator vanished")),
                    };
                    agree(comm, r, skip_p)?;
                    st.counts.applies += 1;
                    let c = S::from_real((1.0 - theta) * dt);
                    if need_tmp {
                        k.copy(&mut self.rhs, u, par);
                        k.axpy(c, &self.tmp, &mut self.rhs, par);
                    } else {
                        k.xpay(u, c, &mut self.rhs, par);
                    }
                } else {
                    k.copy(&mut self.rhs, u, par);
                }
                if !p.explicit_is_zero() {
                    let r = p.rhs_explicit(t0, u, &mut self.tmp).map_err(op_err);
                    agree(comm, r, skip_p)?;
                    st.counts.applies += 1;
                    k.axpy(S::from_real(dt), &self.tmp, &mut self.rhs, par);
                }
                if p.has_implicit_affine() {
                    for (tt, w) in [(t0, 1.0 - theta), (t1, theta)] {
                        if w != 0.0 {
                            let r = p.implicit_affine(tt, u, &mut self.g).map_err(op_err);
                            agree(comm, r, skip_p)?;
                            k.axpy(S::from_real(w * dt), &self.g, &mut self.rhs, par);
                        }
                    }
                }
                st.timings.rhs += tr.elapsed().as_secs_f64();
                let ts = Instant::now();
                if theta > 0.0 {
                    let Some(l) = p.implicit(t1, u) else {
                        return Err(SolverError::InvalidInput("implicit operator vanished"));
                    };
                    let mut a = Shifted::new(l, S::from_real(-theta * dt), S::one());
                    if self.solver.is_none() {
                        let method = opts.method.unwrap_or_else(|| {
                            let pr = a.properties();
                            if pr.hermitian && pr.positive_definite {
                                Method::Cg
                            } else if pr.is_symmetric() {
                                Method::Cocg
                            } else {
                                Method::Gmres
                            }
                        });
                        let inner = opts.inner.clone().with_rtol(opts.inner_rtol_value());
                        let s = LinearSolver::new(method, inner).map_err(|e| {
                            e.widen()
                                .map_method(|failure| TimeFailure::Inner { step, failure })
                        })?;
                        self.solver = Some(s);
                    }
                    let Some(solver) = self.solver.as_mut() else {
                        return Err(SolverError::InvalidInput("inner solver"));
                    };
                    let o = solver.solve(&mut a, m, comm, &self.rhs, u).map_err(|e| {
                        e.map_method(|failure| TimeFailure::Inner { step, failure })
                    })?;
                    let c = &o.stats.counts;
                    st.counts.applies += c.matvecs;
                    st.counts.inner_iters += c.iters;
                    st.counts.max_inner_iters = st.counts.max_inner_iters.max(c.iters);
                } else {
                    k.copy(u, &self.rhs, par);
                }
                st.timings.solve += ts.elapsed().as_secs_f64();
            } else {
                // RK4: k_1 .. k_4 in the stages, the stage point in rhs, tmp a scratch
                let t0 = step as f64 * dt;
                let tr = Instant::now();
                let [k1, k2, k3, k4] = match self.stages.get_mut(..4) {
                    Some([a, b, c, d]) => [a, b, c, d],
                    _ => return Err(SolverError::InvalidInput("stage vectors")),
                };
                k.copy(&mut self.rhs, u, par);
                st.counts.applies += eval_full::<S, P, M::Error, C>(
                    p,
                    comm,
                    t0,
                    &self.rhs,
                    k1,
                    &mut self.tmp,
                    par,
                    skip_p,
                )?;
                k.copy(&mut self.rhs, u, par);
                k.axpy(S::from_real(0.5 * dt), k1, &mut self.rhs, par);
                st.counts.applies += eval_full::<S, P, M::Error, C>(
                    p,
                    comm,
                    t0 + 0.5 * dt,
                    &self.rhs,
                    k2,
                    &mut self.tmp,
                    par,
                    skip_p,
                )?;
                k.copy(&mut self.rhs, u, par);
                k.axpy(S::from_real(0.5 * dt), k2, &mut self.rhs, par);
                st.counts.applies += eval_full::<S, P, M::Error, C>(
                    p,
                    comm,
                    t0 + 0.5 * dt,
                    &self.rhs,
                    k3,
                    &mut self.tmp,
                    par,
                    skip_p,
                )?;
                k.copy(&mut self.rhs, u, par);
                k.axpy(S::from_real(dt), k3, &mut self.rhs, par);
                st.counts.applies += eval_full::<S, P, M::Error, C>(
                    p,
                    comm,
                    t0 + dt,
                    &self.rhs,
                    k4,
                    &mut self.tmp,
                    par,
                    skip_p,
                )?;
                // u += dt/6 (k1 + 2 k2 + 2 k3 + k4)
                k.axpy(S::from_real(dt / 6.0), k1, u, par);
                k.axpy(S::from_real(dt / 3.0), k2, u, par);
                k.axpy(S::from_real(dt / 3.0), k3, u, par);
                k.axpy(S::from_real(dt / 6.0), k4, u, par);
                st.timings.rhs += tr.elapsed().as_secs_f64();
            }
            step += 1;
            st.counts.steps += 1;
            if opts.monitor_norm {
                let nn = norm(comm, u)?;
                if !nn.is_finite() {
                    return Err(SolverError::Method(TimeFailure::NonFinite { step }));
                }
                let d = (nn - st.counts.monitor0.unwrap_or(nn)).abs();
                st.counts.max_monitor_drift = st.counts.max_monitor_drift.max(d);
            }
            let tc = Instant::now();
            while ti < times.len() && out_steps[ti] == step {
                let r = out(p, comm, times[ti], u);
                agree(comm, callback(r), false)?;
                ti += 1;
            }
            if let Some(ckpt) = ckpt.as_mut() {
                let cursor = TimeCursor { step, ti };
                let r = ckpt(
                    p,
                    comm,
                    TimeStep {
                        cursor,
                        t: step as f64 * dt,
                        u,
                        stats: &st,
                    },
                );
                agree(comm, callback(r), false)?;
            }
            st.timings.callbacks += tc.elapsed().as_secs_f64();
        }
        st.timings.total = t_start.elapsed().as_secs_f64();
        Ok(Outcome::new(TimeCursor { step, ti }, st, resumed))
    }

    /// [`Self::run_resumable`] from the start, without checkpoints: no callback agreement per step (an explicit
    /// scheme on an [`Infallible`] problem without `monitor_norm` does no reduction per step).
    pub fn run<P, M, C>(
        &mut self,
        p: &mut P,
        m: &mut M,
        comm: &mut C,
        u: &mut [S],
        times: &[f64],
        out: impl FnMut(&mut P, &mut C, f64, &[S]) -> Result<(), CallbackError>,
    ) -> Result<Outcome<TimeCursor, TimeStats>, TimeError<P::Error, M::Error>>
    where
        P: SemiDiscrete<S>,
        M: Preconditioner<S> + ?Sized,
        C: Comm + ?Sized,
    {
        let no_ckpt = None::<fn(&mut P, &mut C, TimeStep<'_, S>) -> Result<(), CallbackError>>;
        self.run_first(p, m, comm, u, times, None, out, no_ckpt)
    }
}

/// The step of every output time: each a multiple of `dt` (to `1e-9` relative), non-decreasing, and not before the
/// start cursor's step (local check).
fn output_steps<A, M>(
    times: &[f64],
    dt: f64,
    cursor: Option<&TimeCursor>,
) -> Result<Vec<u64>, TimeError<A, M>> {
    let mut out = Vec::with_capacity(times.len());
    for &t in times {
        let k = (t / dt).round();
        if !(t.is_finite() && t >= 0.0 && (k * dt - t).abs() <= 1e-9 * t.max(dt)) {
            return Err(SolverError::InvalidInput(
                "output times must be finite, >= 0 and multiples of dt",
            ));
        }
        out.push(k as u64);
    }
    if out.windows(2).any(|w| w[0] > w[1]) {
        return Err(SolverError::InvalidInput(
            "output times must be non-decreasing",
        ));
    }
    if let Some(c) = cursor
        && (c.ti > times.len() || out.get(c.ti).is_some_and(|&k| k < c.step))
    {
        return Err(SolverError::InvalidInput(
            "the start cursor does not fit the output times",
        ));
    }
    Ok(out)
}

/// `out = F_E(t, u) + L(t, u) u + g(t, u)` (the parts the problem has), `tmp` a scratch; returns the operator
/// applications.
#[allow(clippy::too_many_arguments)]
fn eval_full<S, P, ME, C>(
    p: &mut P,
    comm: &mut C,
    t: f64,
    u: &[S],
    out: &mut [S],
    tmp: &mut [S],
    par: bool,
    skip_p: bool,
) -> Result<u64, TimeError<P::Error, ME>>
where
    S: Scalar,
    P: SemiDiscrete<S>,
    C: Comm + ?Sized,
{
    let k = Host;
    let op_err =
        |e: P::Error| -> TimeError<P::Error, ME> { SolverError::Operator(ApplyError::Operator(e)) };
    let mut applies = 0;
    if p.explicit_is_zero() {
        k.fill(out, S::zero(), par);
    } else {
        let r = p.rhs_explicit(t, u, out).map_err(op_err);
        agree(comm, r, skip_p)?;
        applies += 1;
    }
    let has_l = p.implicit(t, u).is_some();
    if has_l {
        let r = match p.implicit(t, u) {
            Some(l) => l.apply(u, tmp).map_err(op_err),
            None => Err(SolverError::InvalidInput("implicit operator vanished")),
        };
        agree(comm, r, skip_p)?;
        applies += 1;
        k.axpy(S::one(), tmp, out, par);
    }
    if p.has_implicit_affine() {
        let r = p.implicit_affine(t, u, tmp).map_err(op_err);
        agree(comm, r, skip_p)?;
        k.axpy(S::one(), tmp, out, par);
    }
    Ok(applies)
}

/// The Schrödinger form `du/dt = -i H u` of a Hermitian `H` (a [`LinearOperator<c64>`]): its implicit operator is
/// `L = -i H` (as a [`Shifted`]), its explicit part zero.
#[derive(Debug)]
pub struct UnitaryProblem<Op> {
    l: Shifted<c64, Op>,
}

impl<Op: LinearOperator<c64>> UnitaryProblem<Op> {
    /// `du/dt = -i h u`.
    pub fn new(h: Op) -> Self {
        Self {
            l: Shifted::new(h, c64::new(0.0, -1.0), c64::new(0.0, 0.0)),
        }
    }
    /// The operator `H`.
    pub fn hamiltonian(&self) -> &Op {
        &self.l.op
    }
    /// The operator `H`, mutably.
    pub fn hamiltonian_mut(&mut self) -> &mut Op {
        &mut self.l.op
    }
    /// `L = -i H`.
    pub fn generator(&mut self) -> &mut Shifted<c64, Op> {
        &mut self.l
    }
    /// Unwrap `H`.
    pub fn into_inner(self) -> Op {
        self.l.op
    }
}

impl<Op: DistOperator> DistOperator for UnitaryProblem<Op> {
    fn global_len(&self) -> u64 {
        self.l.op.global_len()
    }
    fn local_range(&self) -> Range<u64> {
        self.l.op.local_range()
    }
    fn identity_entries(&self) -> Vec<(String, String)> {
        self.l.op.identity_entries()
    }
    fn local_len(&self) -> usize {
        self.l.op.local_len()
    }
}

impl<Op: LinearOperator<c64>> SemiDiscrete<c64> for UnitaryProblem<Op> {
    type Error = Op::Error;
    fn rhs_explicit(&mut self, _t: f64, _u: &[c64], f: &mut [c64]) -> Result<(), Self::Error> {
        f.iter_mut().for_each(|v| *v = c64::new(0.0, 0.0));
        Ok(())
    }
    fn explicit_is_zero(&self) -> bool {
        true
    }
    fn implicit(
        &mut self,
        _t: f64,
        _u: &[c64],
    ) -> Option<&mut dyn LinearOperator<c64, Error = Self::Error>> {
        Some(&mut self.l)
    }
}

/// Which propagator an output of [`compare`] comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Propagator {
    /// the θ-method of the [`TimeOpts`] (Crank-Nicolson for `θ = 1/2`)
    Theta,
    /// the Lanczos propagator ([`Evolver`])
    Lanczos,
}

/// Failures of [`compare`].
#[derive(Debug)]
#[non_exhaustive]
pub enum CompareFailure {
    /// the θ-method failed
    Time(TimeFailure),
    /// the Lanczos propagator failed
    Krylov(KrylovFailure),
}

impl std::fmt::Display for CompareFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CompareFailure::Time(e) => write!(f, "θ-method: {e}"),
            CompareFailure::Krylov(e) => write!(f, "Lanczos: {e}"),
        }
    }
}

impl std::error::Error for CompareFailure {}

/// The error of [`compare`].
pub type CompareError<E> = SolverError<ApplyError<E, Infallible>, CompareFailure>;

/// What [`compare`] returns.
#[derive(Debug)]
#[non_exhaustive]
pub struct Comparison {
    /// the θ-method run
    pub theta: Outcome<TimeCursor, TimeStats>,
    /// the Lanczos run
    pub lanczos: Outcome<crate::krylov::Cursor, KrylovStats>,
    /// `|u_theta - u_lanczos| / |u_lanczos|` at the last time
    pub rel_diff: f64,
}

impl Comparison {
    /// The Lanczos run's deterministic counters.
    pub fn lanczos_counts(&self) -> &KrylovCounts {
        &self.lanczos.stats.counts
    }
}

/// Run the θ-method ([`Integrator`] on [`UnitaryProblem`], Jacobi-preconditioned on its system if `H` provides
/// its diagonal) and the Lanczos propagator ([`Evolver::evolve`]) on one Hermitian operator `H`, with the same
/// output `times` and the same `out` callback (told which propagator called). On entry `u_theta` and `u_lanczos`
/// hold the same initial state; on return, each propagator's state at the last time. **Collective.**
#[allow(clippy::too_many_arguments)]
pub fn compare<Op, C>(
    h: &mut Op,
    comm: &mut C,
    u_theta: &mut [c64],
    u_lanczos: &mut [c64],
    times: &[f64],
    theta: &TimeOpts,
    lanczos: &KrylovOpts,
    mut out: impl FnMut(Propagator, &mut C, f64, &[c64]) -> Result<(), CallbackError>,
) -> Result<Comparison, CompareError<<Op as HermitianOperator>::Error>>
where
    Op: HermitianOperator + LinearOperator<c64, Error = <Op as HermitianOperator>::Error>,
    C: Comm,
{
    let to_time = |e: TimeError<<Op as HermitianOperator>::Error, Infallible>| {
        e.map_method(CompareFailure::Time)
    };
    let mut integ = Integrator::<c64>::new(theta.clone(), h.local_len())
        .map_err(|e| e.widen().map_method(CompareFailure::Time))?;
    // the θ-method on -i H, with Jacobi on its system when H gives its diagonal
    let theta_out = {
        let mut prob = UnitaryProblem::new(&mut *h);
        let jac = Jacobi::new(&integ.theta_system(prob.generator()));
        let (mut pre, local): (Box<dyn Preconditioner<c64, Error = Infallible>>, _) = match jac {
            Ok(j) => (Box::new(j.with_par(theta.par)), Ok(())),
            // the operator type decides this, the same on every PE
            Err(SolverError::Unsupported(_)) => (Box::new(Identity::new(&prob)), Ok(())),
            Err(e) => (
                Box::new(Identity::new(&prob)),
                Err(e.widen().map_method(|failure| {
                    CompareFailure::Time(TimeFailure::Inner { step: 0, failure })
                })),
            ),
        };
        // a zero diagonal on one PE only is agreed here
        let local: Result<(), CompareError<<Op as HermitianOperator>::Error>> = local;
        agree(comm, local, false)?;
        integ
            .run(&mut prob, &mut *pre, comm, u_theta, times, |_, c, t, u| {
                out(Propagator::Theta, c, t, u)
            })
            .map_err(to_time)?
    };
    let mut ev =
        Evolver::new(lanczos.clone()).map_err(|e| e.widen().map_method(CompareFailure::Krylov))?;
    let lan = ev
        .evolve(h, comm, u_lanczos, times, |_, c, t, u| {
            out(Propagator::Lanczos, c, t, u)
        })
        .map_err(|e| {
            e.map_operator(ApplyError::Operator)
                .map_method(CompareFailure::Krylov)
        })?;
    let k = Host;
    let mut d = vec![c64::new(0.0, 0.0); u_theta.len()];
    k.copy(&mut d, u_theta, theta.par);
    k.axpy(c64::new(-1.0, 0.0), u_lanczos, &mut d, theta.par);
    let mut b = [
        k.local_norm2(&d, theta.par),
        k.local_norm2(u_lanczos, theta.par),
    ];
    comm.allreduce_sum(&mut b)?;
    Ok(Comparison {
        theta: theta_out,
        lanczos: lan,
        rel_diff: (b[0] / b[1]).sqrt(),
    })
}
