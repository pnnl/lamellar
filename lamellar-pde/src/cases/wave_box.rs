//! Case 4 (smoke): the wave equation `u_tt = Δ_h u` on `[0, 1]^D` with homogeneous Dirichlet data, from a standing
//! wave at rest, with [`Scheme::Leapfrog`] or [`Scheme::Newmark`] through `Integrator::run_second_order`.
//!
//! The initial state is the discrete eigenmode `φ_k(x) = prod_d sin(π k_d x_d)` of the FD2 or FD4 Laplacian (the odd
//! reflection keeps the sine modes exact eigenvectors), with eigenvalue `-ω_h^2`, so the semi-discrete solution is
//! `cos(ω_h t) φ_k`: the error measured is the time error alone.
//!
//! Checks ([`run`]):
//! - the relative grid error at `t_end` against `cos(ω_h t) φ_k`, below `ω_h^3 dt^2 t / 6` (twice the phase-error
//!   bound of the average-acceleration Newmark scheme, `ω^3 dt^2 t / 12`, which is larger than leapfrog's `/ 24`)
//!   plus `1e-10` for the inner solves;
//! - the relative drift of the discrete energy `(|v|^2 + <u, K u>) / 2`: Newmark (average acceleration) conserves it
//!   to the inner tolerance (bound `1e-9`); leapfrog conserves a modified energy, so `E` oscillates by `O((ω dt)^2)`
//!   (bound `(ω_h dt)^2 / 2`).

#![forbid(unsafe_code)]

use crate::bc::Homogeneous;
use crate::error::{PdeError, PdeFailure, PdeLocalError};
use crate::grid::{Boundary, Grid, GridLayout};
use crate::report::{CaseReport, rel_diff};
use crate::stencil::{FdOrder, Laplacian, StencilOperator};
use lamellar_solvers::comm::Comm;
use lamellar_solvers::layout::DistOperator;
use lamellar_solvers::linear::{Jacobi, LinearOperator, LinearOpts};
use lamellar_solvers::time::{Integrator, Scheme, SecondOrder, StiffnessOperator, TimeOpts};
use std::convert::Infallible;
use std::ops::Range;

/// The specification of a case-4 smoke run.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Spec<const D: usize> {
    /// interior points per dimension
    pub n: u64,
    /// the mode numbers (each in `1 ..= n`)
    pub k: [u32; D],
    /// the Laplacian's order
    pub order: FdOrder,
    /// [`Scheme::Leapfrog`] or [`Scheme::Newmark`]
    pub scheme: Scheme,
    /// the time step
    pub dt: f64,
    /// the final time
    pub t_end: f64,
}

impl<const D: usize> Spec<D> {
    /// Mode `k` on `n^D` points, leapfrog, `dt = 0.2 h` (stable: `ω_max dt < 2`), to `t = 0.5`.
    pub fn new(n: u64, k: [u32; D], order: FdOrder) -> Self {
        let h = 1.0 / (n as f64 + 1.0);
        Self {
            n,
            k,
            order,
            scheme: Scheme::Leapfrog,
            dt: 0.5 / (0.5 / (0.2 * h)).ceil(),
            t_end: 0.5,
        }
    }
    /// Set the scheme.
    #[must_use]
    pub fn with_scheme(mut self, s: Scheme) -> Self {
        self.scheme = s;
        self
    }
    /// Set the step (the final time must be a multiple of it).
    #[must_use]
    pub fn with_dt(mut self, dt: f64) -> Self {
        self.dt = dt;
        self
    }
    /// The grid.
    pub fn grid(&self) -> Result<Grid<D>, PdeLocalError> {
        Grid::cube(self.n, 0.0, 1.0, Boundary::Dirichlet)
    }
    /// `ω_h^2`, the discrete eigenvalue of `-Δ_h` for the mode.
    pub fn omega2(&self) -> f64 {
        let h = 1.0 / (self.n as f64 + 1.0);
        self.k
            .iter()
            .map(|&k| {
                let th = std::f64::consts::PI * k as f64 * h;
                match self.order {
                    FdOrder::Fd2 => (2.0 - 2.0 * th.cos()) / (h * h),
                    _ => (30.0 - 32.0 * th.cos() + 2.0 * (2.0 * th).cos()) / (12.0 * h * h),
                }
            })
            .sum()
    }
    /// Check the parameters: modes in range, a leapfrog step inside the stability limit `ω_max dt < 2`, `t_end` a
    /// multiple of `dt`.
    pub fn validate(&self) -> Result<(), PdeLocalError> {
        if self.n < 4 || self.k.iter().any(|&k| k == 0 || k as u64 > self.n) {
            return Err(PdeLocalError::Invalid(
                "wave_box: n >= 4 and modes in 1 ..= n",
            ));
        }
        if !matches!(self.scheme, Scheme::Leapfrog | Scheme::Newmark { .. }) {
            return Err(PdeLocalError::Invalid("wave_box: leapfrog or Newmark"));
        }
        let h = 1.0 / (self.n as f64 + 1.0);
        // the largest eigenvalue of -Δ_h: 4 D / h^2 (FD2), 16 D / (3 h^2) (FD4)
        let lmax = match self.order {
            FdOrder::Fd2 => 4.0 * D as f64 / (h * h),
            _ => 16.0 * D as f64 / (3.0 * h * h),
        };
        if self.scheme == Scheme::Leapfrog && lmax.sqrt() * self.dt >= 2.0 {
            return Err(PdeLocalError::Invalid(
                "wave_box: the leapfrog step is above the stability limit",
            ));
        }
        let steps = self.t_end / self.dt;
        if !(self.dt > 0.0 && (steps - steps.round()).abs() <= 1e-9 * steps) {
            return Err(PdeLocalError::Invalid(
                "wave_box: t_end must be a multiple of dt",
            ));
        }
        Ok(())
    }
    /// `φ_k` at `x`.
    pub fn mode(&self, x: [f64; D]) -> f64 {
        (0..D)
            .map(|d| (std::f64::consts::PI * self.k[d] as f64 * x[d]).sin())
            .product()
    }
}

/// `u'' = Δ_h u` as a [`SecondOrder`] problem: `K = -Δ_h` (SPD on the homogeneous-Dirichlet grid).
pub struct Wave<const D: usize> {
    lap: StencilOperator<f64, Laplacian<D>, Homogeneous, D>,
}

impl<const D: usize> Wave<D> {
    /// The serial problem.
    pub fn serial(spec: &Spec<D>) -> Result<Self, PdeLocalError> {
        let g = spec.grid()?;
        let lap = StencilOperator::serial(g.clone(), Laplacian::new(&g, spec.order), Homogeneous)?;
        Ok(Self { lap })
    }
    /// **Collective**: the distributed problem on `decomp`.
    #[cfg(feature = "lamellar")]
    pub fn new(
        team: &std::sync::Arc<lamellar::LamellarTeam>,
        spec: &Spec<D>,
        decomp: crate::grid::BoxDecomp<D>,
        opts: crate::halo::GridHaloOpts,
    ) -> Result<Self, PdeError<Infallible>> {
        let g = spec.grid()?;
        let lap = StencilOperator::new(
            team,
            g.clone(),
            decomp,
            Laplacian::new(&g, spec.order),
            Homogeneous,
            opts,
        )?;
        Ok(Self { lap })
    }
    /// The layout.
    pub fn layout(&self) -> &GridLayout<D> {
        self.lap.layout()
    }
}

impl<const D: usize> DistOperator for Wave<D> {
    fn global_len(&self) -> u64 {
        self.lap.global_len()
    }
    fn local_range(&self) -> Range<u64> {
        self.lap.local_range()
    }
    fn identity_entries(&self) -> Vec<(String, String)> {
        self.lap.identity_entries()
    }
}

impl<const D: usize> SecondOrder<f64> for Wave<D> {
    type Error = Infallible;
    fn apply_k(&mut self, u: &[f64], y: &mut [f64]) -> Result<(), Infallible> {
        self.lap.apply(u, y)?;
        y.iter_mut().for_each(|v| *v = -*v);
        Ok(())
    }
    fn k_diagonal(&self, d: &mut [f64]) -> Option<()> {
        self.lap.diagonal(d)?;
        d.iter_mut().for_each(|v| *v = -*v);
        Some(())
    }
}

/// A solver error as the crate's (`Method` through `f`; an operator error cannot occur: the grid operators are
/// infallible).
fn conv<E, K>(
    e: lamellar_solvers::SolverError<E, K>,
    f: impl FnOnce(K) -> PdeFailure,
) -> PdeError<Infallible> {
    use lamellar_solvers::SolverError as S;
    match e {
        S::Method(k) => S::Method(f(k)),
        S::InvalidOpts(s) => S::InvalidOpts(s),
        S::InvalidInput(s) => S::InvalidInput(s),
        S::Shape {
            what,
            expected,
            got,
        } => S::Shape {
            what,
            expected,
            got,
        },
        S::Callback(c) => S::Callback(c),
        S::Checkpoint(c) => S::Checkpoint(c),
        S::Comm(c) => S::Comm(c),
        S::Unsupported(s) => S::Unsupported(s),
        S::Remote => S::Remote,
        _ => S::InvalidInput("wave_box: an operator error"),
    }
}

/// **Collective**: run the case on `wave` (built from `spec`) and report the error against `cos(ω_h t) φ_k` and the
/// energy drift (module documentation); also returns this PE's final `u`.
pub fn run<C: Comm + ?Sized, const D: usize>(
    wave: &mut Wave<D>,
    comm: &mut C,
    spec: &Spec<D>,
) -> Result<(CaseReport, Vec<f64>), PdeError<Infallible>> {
    spec.validate()?;
    let lay = wave.layout().clone();
    let nl = lay.local_len();
    let opts = TimeOpts::new(spec.scheme, spec.dt)
        .with_inner(LinearOpts::new(1e-13, 500))
        .with_monitor_norm(true);
    let mut integ = Integrator::<f64>::new(opts, nl).map_err(|e| conv(e, PdeFailure::Time))?;
    let mut m = Jacobi::new_agreed(comm, &integ.newmark_system(StiffnessOperator(&mut *wave)))
        .map_err(|e| conv(e, PdeFailure::Linear))?;
    let mut u = vec![0.0; nl];
    crate::grid::field::fill(&lay, &mut u, |x| spec.mode(x))?;
    let mut v = vec![0.0; nl];
    let o = integ
        .run_second_order(
            wave,
            &mut m,
            comm,
            &mut u,
            &mut v,
            &[spec.t_end],
            None,
            |_, _, _, _, _| Ok(()),
            |_, _, _| Ok(()),
        )
        .map_err(|e| conv(e, PdeFailure::Time))?;
    let w2 = spec.omega2();
    let w = w2.sqrt();
    let c = (w * spec.t_end).cos();
    let mut ex = vec![0.0; nl];
    crate::grid::field::fill(&lay, &mut ex, |x| c * spec.mode(x))?;
    let err = rel_diff(comm, &u, &ex)?;
    let cnt = &o.stats.counts;
    let drift = cnt.max_norm_drift / cnt.norm0.unwrap_or(1.0);
    let (ebound, ewhy) = match spec.scheme {
        Scheme::Leapfrog => (
            0.5 * w2 * spec.dt * spec.dt,
            "leapfrog conserves a modified energy: E oscillates by O((w dt)^2)",
        ),
        _ => (
            1e-9,
            "average-acceleration Newmark conserves E to the inner tolerance",
        ),
    };
    let mut r = CaseReport::new("wave_box");
    r.value("n", spec.n as f64)
        .value("d", D as f64)
        .value("dt", spec.dt)
        .value("steps", cnt.steps as f64)
        .value("inner_iters", cnt.inner_iters as f64)
        .check(
            "err_vs_standing_wave",
            err,
            w * w2 * spec.dt * spec.dt * spec.t_end / 6.0 + 1e-10,
            "the phase error: below w^3 dt^2 t / 6 (+ 1e-10 for the inner solves)",
        )
        .check("energy_drift", drift, ebound, ewhy);
    Ok((r, u))
}
