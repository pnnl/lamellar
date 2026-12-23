//! Painlevé I test cases for the nonlinear solver stack: `q'' = 6 q^2 + t`, against the high-precision (mpmath)
//! references of `tools/oracles/painleve1` ([`mod@reference`]). Not physics and not a scaling case: hard,
//! well-characterised problems for Newton-Krylov, its globalization and continuation, and the fixed-step integrators.
//!
//! # (a) The seeded pole-to-pole trajectory ([`track`])
//!
//! From the pole datum `(t*, h)` (the Laurent series `q = D^-2 - (t*/10) D^2 - (1/6) D^3 + h D^4 + ...`,
//! `D = t - t*`, [`Laurent`]), each leg starts at `t* ± d0` from the series, integrates along the real axis with the
//! fixed-step [`Scheme::Rk4`] of `lamellar_solvers::time` up to the first output point with `|q| >= q_match`
//! (the integration runs in chunks of `chunk` steps through `Integrator::run_resumable`, which continues a run
//! bitwise from its cursor: the existing way to stop at a cutoff without event detection), and fits the next datum by
//! [`newton_krylov`] on the 2 x 2 matching problem [`PoleFit`] (`q, q'` of the series against the integrated values,
//! relative residuals). The seed is `(2^(1/5) a_seed, 0)`, `a_seed` = [`A_SEED`] (arXiv:2608.12191 v2, sec. 9.7).
//!
//! Every leg is integrated twice, with `dt` and `2 dt`, to the same output times: the relative difference of the
//! states at the matching point, divided by 15 (RK4), is the leg's stated accuracy `eps`, and the run's `eps` is the
//! largest over the legs. The checks against the reference use the oracle's tolerance `10 A_j max(eps, 1e3 u)`,
//! with `A_j` the amplification of relative state errors into the datum along the trajectory
//! ([`reference::POLES`]); where that tolerance is vacuous (the poles past the long leg, `A ~ 1e13`) the value is
//! reported and not enforced. The invariant: the finite part of `H = q'^2/2 - 2 q^3 - t q` at the pole is `-14 h`
//! ([`Laurent::finite_h`]), to `10 max(eps, 1e3 u) H_scale` (`H_scale` the size of the cancelling terms).
//!
//! # (b) The tritronquée solution ([`Tritronquee`], [`run_tritronquee`])
//!
//! The real tritronquée (`y ~ -sqrt(-t/6)` as `t -> -inf`, no oscillation) is pole-free in `|arg z| > 2 pi / 5`, so
//! on the imaginary axis. On the real axis the linearization about `-sqrt(-t/6)` is oscillatory, so a Dirichlet BVP
//! on a truncated real interval has a singular Jacobian at a sequence of interval lengths (one per half period of
//! the linearization; about 23 on `[-20, 0]`). The case therefore solves the two-point BVP on the segment
//! `z = i L sigma`, `sigma in (-1, 1)`, where the linearization is exponentially dichotomous:
//! `y_sigma sigma + 6 L^2 y^2 + i L^3 sigma = 0`, Dirichlet data from the optimally truncated asymptotic series
//! ([`asym_eval`]) at `z = +- i L`, on a distributed 1-D grid (FD4 Laplacian with [`GhostRule::Extrapolate`]), by
//! [`continuation()`] in the half-length `L` (secant predictor) with Newton-Krylov (GMRES, preconditioned by the
//! per-PE tridiagonal block of the FD2 Jacobian). Outputs: `y(0)`, `y'(0) = dy/dz (0)` (the real-axis derivative),
//! and `y(i s)` on `s = 0, 1/2, ...`. The stated `eps` is the Richardson estimate from the grid with half the points
//! (FD4: difference / 15) plus 100 times the smallest term of the asymptotic series at `L` (the boundary data's
//! error is about 40 times that term, measured by the oracle).
//!
//! The real-axis profile and the tritronquée's first real pole then follow by RK4 from the BVP's `(y(0), y'(0))`
//! ([`real_profile`], and [`next_pole`] from an initial value).

#![forbid(unsafe_code)]

pub mod reference;

use crate::bc::BoundaryData;
use crate::error::{PdeError, PdeLocalError, pde_error};
use crate::grid::{Boundary, Grid, GridLayout};
use crate::report::CaseReport;
use crate::stencil::{FdOrder, GhostRule, Laplacian, StencilOperator};
use lamellar_solvers::c64;
use lamellar_solvers::comm::{Comm, SerialComm};
use lamellar_solvers::layout::DistOperator;
use lamellar_solvers::linear::{Identity, LinearOperator, LinearOpts, OpProps, Preconditioner};
use lamellar_solvers::nonlinear::{
    ContinuationOpts, Forcing, NewtonCounts, NewtonOpts, NonlinearProblem, ParamProblem, Predictor,
    continuation, newton_krylov,
};
use lamellar_solvers::time::{Integrator, Scheme, SemiDiscrete, TimeCounts, TimeCursor, TimeOpts};
use lamellar_solvers::{SolverError, Start};
use std::convert::Infallible;
use std::ops::Range;

/// The seed: `a_seed` of the paper's sec. 9.7, the `n = 1` zero of the lateral determinant.
pub const A_SEED: f64 = -6.206794377;

/// `u = 2^-53`, the unit roundoff of binary64.
pub const U: f64 = f64::EPSILON / 2.0;

/// The floor of every stated accuracy: `1e3 u`.
pub const EPS_FLOOR: f64 = 1e3 * U;

/// The seed pole datum `(t*, h) = (a_seed / 2^(-1/5), 0)`.
pub fn seed() -> (f64, f64) {
    (A_SEED / 2f64.powf(-0.2), 0.0)
}

// ------------------------------------------------------------------------------------------------ Laurent series

/// The Laurent series `q = sum_{k >= -2} c_k D^k` at a pole with datum `(t*, h)`, to order `M`, with the partial
/// derivatives of every `c_k` with respect to `t*` and `h`: `(k(k-1) - 12) c_k = 6 sum' c_i c_j + [k = 2] t* +
/// [k = 3]`, the sum over `i + j = k - 2` without the two terms `c_{-2} c_k`; `c_4 = h` is free.
#[derive(Clone, Debug, PartialEq)]
pub struct Laurent {
    ts: f64,
    h: f64,
    c: Vec<f64>,
    dts: Vec<f64>,
    dh: Vec<f64>,
}

impl Laurent {
    /// The series of order `order` (at least 4).
    pub fn new(ts: f64, h: f64, order: usize) -> Self {
        let m = order.max(4) as i64;
        let n = (m + 3) as usize;
        let (mut c, mut dts, mut dh) = (vec![0.0; n], vec![0.0; n], vec![0.0; n]);
        c[0] = 1.0;
        for k in -1..=m {
            let ki = (k + 2) as usize;
            if k == 4 {
                c[ki] = h;
                dh[ki] = 1.0;
                continue;
            }
            let (mut s, mut sd, mut sh) = (0.0, 0.0, 0.0);
            for i in -1..k {
                let j = k - 2 - i;
                if j < -1 {
                    continue;
                }
                let (a, b) = ((i + 2) as usize, (j + 2) as usize);
                s += c[a] * c[b];
                sd += dts[a] * c[b] + c[a] * dts[b];
                sh += dh[a] * c[b] + c[a] * dh[b];
            }
            let den = (k * (k - 1) - 12) as f64;
            let forcing = match k {
                2 => ts,
                3 => 1.0,
                _ => 0.0,
            };
            c[ki] = (6.0 * s + forcing) / den;
            dts[ki] = (6.0 * sd + if k == 2 { 1.0 } else { 0.0 }) / den;
            dh[ki] = 6.0 * sh / den;
        }
        Self { ts, h, c, dts, dh }
    }
    /// `t*`.
    pub fn ts(&self) -> f64 {
        self.ts
    }
    /// `h`.
    pub fn h(&self) -> f64 {
        self.h
    }
    /// The order `M`.
    pub fn order(&self) -> usize {
        self.c.len() - 3
    }
    /// The coefficient `c_k` (`k >= -2`; zero past the order).
    pub fn coeff(&self, k: i64) -> f64 {
        usize::try_from(k + 2)
            .ok()
            .and_then(|i| self.c.get(i).copied())
            .unwrap_or(0.0)
    }
    /// `(sum v_k D^k, sum k v_k D^(k-1), sum k (k-1) v_k D^(k-2))` for the coefficient vector `v`.
    fn sum3(v: &[f64], d: f64) -> (f64, f64, f64) {
        let (mut q, mut p, mut pp) = (0.0, 0.0, 0.0);
        let (id, mut pw) = (1.0 / d, 1.0 / (d * d)); // D^k, from k = -2
        for (i, &x) in v.iter().enumerate() {
            let k = i as f64 - 2.0;
            q += x * pw;
            p += k * x * pw * id;
            pp += k * (k - 1.0) * x * pw * id * id;
            pw *= d;
        }
        (q, p, pp)
    }
    /// `(q, q')` at `D = t - t*`.
    pub fn eval(&self, d: f64) -> (f64, f64) {
        let (q, p, _) = Self::sum3(&self.c, d);
        (q, p)
    }
    /// The Laurent series of `H = q'^2/2 - 2 q^3 - (t* + D) q` at the pole: `e_k` for `k = -6 ..= M - 6` (the
    /// complete terms), index `k + 6`. Its `D^0` coefficient is `-14 h` (the identity of the paper's sec. 9.7).
    pub fn hamiltonian_series(&self) -> Vec<f64> {
        let m = self.order() as i64;
        let len = (m + 1) as usize; // k = -6 ..= m - 6
        let q = |k: i64| self.coeff(k);
        let p = |k: i64| (k + 1) as f64 * q(k + 1); // coefficient of D^k in q'
        let mut e = vec![0.0; len];
        for (idx, ek) in e.iter_mut().enumerate() {
            let k = idx as i64 - 6;
            // (q'^2)_k: q' starts at D^-3
            let mut pp = 0.0;
            for i in -3..=(k + 3) {
                pp += p(i) * p(k - i);
            }
            // (q^3)_k: q starts at D^-2
            let mut q3 = 0.0;
            for i in -2..=(k + 4) {
                let mut q2 = 0.0;
                for j in -2..=(k - i + 2) {
                    q2 += q(j) * q(k - i - j);
                }
                q3 += q(i) * q2;
            }
            *ek = pp / 2.0 - 2.0 * q3 - self.ts * q(k) - q(k - 1);
        }
        e
    }
    /// The finite part of `H` at the pole from data `(t, q, q')` near it: `H(t) - sum_{k != 0} e_k D^k`, and the size
    /// `H_scale = q'^2/2 + 2 |q|^3 + |t q|` of the cancelling terms. For the exact solution it is `-14 h`.
    pub fn finite_h(&self, t: f64, q: f64, p: f64) -> (f64, f64) {
        let e = self.hamiltonian_series();
        let d = t - self.ts;
        let mut rest = 0.0;
        for (idx, &ek) in e.iter().enumerate() {
            let k = idx as i32 - 6;
            if k != 0 {
                rest += ek * d.powi(k);
            }
        }
        let hv = p * p / 2.0 - 2.0 * q * q * q - t * q;
        (
            hv - rest,
            p * p / 2.0 + 2.0 * q.abs().powi(3) + (t * q).abs(),
        )
    }
}

// ------------------------------------------------------------------------------------------------ the ODE

/// `q'' = 6 q^2 + t` as a first-order system in the integrator's time `s >= 0`, with `t = t0 + dir s`: `u = (q,
/// dq/dt)`. Serial (one PE owns both unknowns).
#[derive(Clone, Debug)]
struct PoleOde {
    t0: f64,
    dir: f64,
}

impl DistOperator for PoleOde {
    fn global_len(&self) -> u64 {
        2
    }
    fn local_range(&self) -> Range<u64> {
        0..2
    }
}

impl SemiDiscrete<f64> for PoleOde {
    type Error = Infallible;
    fn rhs_explicit(&mut self, s: f64, u: &[f64], f: &mut [f64]) -> Result<(), Infallible> {
        let t = self.t0 + self.dir * s;
        f[0] = self.dir * u[1];
        f[1] = self.dir * (6.0 * u[0] * u[0] + t);
        Ok(())
    }
}

/// When a leg stops.
#[derive(Clone, Copy, Debug)]
enum Stop {
    /// at the first output point with `|q| >= q`
    Q(f64),
    /// at the output time `s` (the integrator's time)
    Time(f64),
}

/// Integrate from `(t0, q0, p0)` in direction `dir` with step `dt`, producing the state at every `every`-th step
/// (`(s, q, q')`), in chunks of `chunk` outputs, until `stop` or the span `max_span`. RK4, serial.
#[allow(clippy::too_many_arguments)]
fn integrate(
    t0: f64,
    dir: f64,
    q0: f64,
    p0: f64,
    dt: f64,
    every: u64,
    chunk: u64,
    stop: Stop,
    max_span: f64,
) -> Result<Vec<(f64, f64, f64)>, PdeError<Infallible>> {
    let mut ode = PoleOde { t0, dir };
    let mut u = vec![q0, p0];
    let mut integ = Integrator::<f64>::new(TimeOpts::new(Scheme::Rk4, dt), 2).map_err(pde_error)?;
    let mut m = Identity::new(&ode);
    let mut rec: Vec<(f64, f64, f64)> = Vec::new();
    let mut counts: Option<TimeCounts> = None;
    let mut base = 0u64; // outputs produced
    loop {
        let times: Vec<f64> = (1..=chunk)
            .map(|i| ((base + i) * every) as f64 * dt)
            .collect();
        let start = counts
            .take()
            .map(|c| Start::new(TimeCursor::new(base * every, 0), c));
        let n0 = rec.len();
        let o = integ
            .run_resumable(
                &mut ode,
                &mut m,
                &mut SerialComm,
                &mut u,
                &times,
                start,
                |_, _, s, v| {
                    rec.push((s, v[0], v[1]));
                    Ok(())
                },
                |_, _, _| Ok(()),
            )
            .map_err(pde_error)?;
        counts = Some(o.stats.counts);
        base += chunk;
        let done = match stop {
            Stop::Q(qm) => rec[n0..].iter().any(|r| r.1.abs() >= qm),
            Stop::Time(s1) => rec[n0..].iter().any(|r| r.0 >= s1 * (1.0 - 1e-12)),
        };
        if done {
            return Ok(rec);
        }
        if !u.iter().all(|v| v.is_finite()) {
            return Err(SolverError::InvalidInput(
                "painleve1: the integration blew up before the cutoff",
            ));
        }
        if (base * every) as f64 * dt > max_span {
            return Err(SolverError::InvalidInput(
                "painleve1: no pole within the integration span",
            ));
        }
    }
}

// ------------------------------------------------------------------------------------------------ the pole fit

/// The 2 x 2 matching problem for `x = (t*, h)`: `F = ((q_L(t_c - t*) - q_c) / |q_c|, (q'_L - q'_c) / |q'_c|)` with
/// the Laurent series of order `order` (relative residuals, so that `|F|` is at the rounding level of the data at
/// convergence). Serial. The Jacobian is exact (the partial derivatives of the coefficients, and `dD/dt* = -1`).
#[derive(Clone, Debug)]
pub struct PoleFit {
    tc: f64,
    qc: f64,
    pc: f64,
    order: usize,
    jac: [[f64; 2]; 2],
}

impl PoleFit {
    /// Match `(q, q') = (qc, pc)` at `tc` with the series of order `order`.
    pub fn new(tc: f64, qc: f64, pc: f64, order: usize) -> Self {
        Self {
            tc,
            qc,
            pc,
            order,
            jac: [[0.0; 2]; 2],
        }
    }
}

impl DistOperator for PoleFit {
    fn global_len(&self) -> u64 {
        2
    }
    fn local_range(&self) -> Range<u64> {
        0..2
    }
}

impl NonlinearProblem<f64> for PoleFit {
    type Error = Infallible;
    fn residual(&mut self, x: &[f64], f: &mut [f64]) -> Result<(), Infallible> {
        let (q, p) = Laurent::new(x[0], x[1], self.order).eval(self.tc - x[0]);
        f[0] = (q - self.qc) / self.qc.abs();
        f[1] = (p - self.pc) / self.pc.abs();
        Ok(())
    }
    fn linearize(&mut self, x: &[f64]) -> Result<(), Infallible> {
        let l = Laurent::new(x[0], x[1], self.order);
        let d = self.tc - x[0];
        let (_, p, pp) = Laurent::sum3(&l.c, d);
        let (qd, pd, _) = Laurent::sum3(&l.dts, d);
        let (qh, ph, _) = Laurent::sum3(&l.dh, d);
        let (sq, sp) = (self.qc.abs(), self.pc.abs());
        // dD/dt* = -1: d q_L / dt* = sum dc_k/dt* D^k - q_L'(D), and likewise for q'
        self.jac = [[(qd - p) / sq, qh / sq], [(pd - pp) / sp, ph / sp]];
        Ok(())
    }
    fn apply_jacobian(&mut self, x: &[f64], y: &mut [f64]) -> Result<(), Infallible> {
        let j = &self.jac;
        y[0] = j[0][0] * x[0] + j[0][1] * x[1];
        y[1] = j[1][0] * x[0] + j[1][1] * x[1];
        Ok(())
    }
}

/// The Newton options of the pole fit: stop at `|F| <= 1e-13` (relative residuals; the rounding floor of the
/// order-30 series near `|q| = 25` is about 1e-14), Eisenstat-Walker forcing, GMRES (exact in 2 steps), `globalization`.
pub fn fit_opts(globalization: lamellar_solvers::nonlinear::Globalization) -> NewtonOpts {
    NewtonOpts::new(0.0, 50)
        .with_atol(1e-13)
        .with_forcing(Forcing::EW)
        .with_globalization(globalization)
        .with_inner(LinearOpts::new(1e-4, 20))
}

/// Fit `(t*, h)` to `(tc, qc, pc)` from `guess` with `opts` (serial). Returns the datum and the Newton counters.
pub fn fit_pole(
    tc: f64,
    qc: f64,
    pc: f64,
    order: usize,
    guess: (f64, f64),
    opts: &NewtonOpts,
) -> Result<((f64, f64), NewtonCounts), PdeError<Infallible>> {
    let mut p = PoleFit::new(tc, qc, pc, order);
    let mut x = vec![guess.0, guess.1];
    let o = newton_krylov(
        &mut p,
        &mut SerialComm,
        &mut x,
        opts,
        |p: &mut PoleFit| Ok(Identity::new(&*p)),
        None,
        |_, _, _| Ok(()),
    )
    .map_err(pde_error)?;
    Ok(((x[0], x[1]), o.stats.counts))
}

// ------------------------------------------------------------------------------------------------ pole tracking

/// The parameters of the pole tracking.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct PoleSpec {
    /// the RK4 step (default `2^-12`)
    pub dt: f64,
    /// the matching threshold `|q| >= q_match` (default 25, `D ~ 0.2`)
    pub q_match: f64,
    /// the Laurent order of the restart and the fit (default 30)
    pub order: usize,
    /// the restart offset from a pole (default 0.25, as the paper's script)
    pub d0: f64,
    /// outputs per integrator call (default 64)
    pub chunk: u64,
    /// the largest leg (default 60)
    pub max_span: f64,
}

impl Default for PoleSpec {
    fn default() -> Self {
        Self {
            dt: 1.0 / 4096.0,
            q_match: 25.0,
            order: 30,
            d0: 0.25,
            chunk: 64,
            max_span: 60.0,
        }
    }
}

impl PoleSpec {
    /// Set the step.
    #[must_use]
    pub fn with_dt(mut self, dt: f64) -> Self {
        self.dt = dt;
        self
    }
    /// Check the parameters.
    pub fn validate(&self) -> Result<(), PdeLocalError> {
        if !(self.dt > 0.0 && self.dt < 0.01 && self.q_match > 4.0 && self.order >= 14)
            || !(self.d0 > 0.0 && self.d0 < 0.5 && self.chunk >= 1 && self.max_span > 0.0)
        {
            return Err(PdeLocalError::Invalid(
                "painleve1: 0 < dt < 0.01, q_match > 4, order >= 14, 0 < d0 < 0.5, chunk >= 1",
            ));
        }
        Ok(())
    }
}

/// One fitted pole.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct PoleDatum {
    /// signed index along the trajectory (`-3 ..= 3`, 0 the seed)
    pub index: i32,
    /// `t*`
    pub ts: f64,
    /// `h`
    pub h: f64,
    /// the matching point `(t_c, q_c, q'_c)`
    pub matching: (f64, f64, f64),
    /// the leg's stated relative accuracy of the state at the matching point (Richardson, RK4)
    pub eps: f64,
    /// the finite part of `H` at the pole plus `14 h`
    pub finite_h_plus_14h: f64,
    /// the size of the cancelling terms of `H` at the matching point
    pub h_scale: f64,
    /// RK4 steps of the leg (the `dt` run)
    pub steps: u64,
    /// Newton iterations of the fit
    pub newton_iters: u64,
}

/// Integrate from `(t0, q0, p0)` in direction `dir` to the next pole and fit it (module documentation).
pub fn next_pole_from(
    spec: &PoleSpec,
    t0: f64,
    q0: f64,
    p0: f64,
    dir: f64,
) -> Result<PoleDatum, PdeError<Infallible>> {
    spec.validate()?;
    // the dt run, with outputs every 2 steps, and the 2 dt run to the same output times
    let fine = integrate(
        t0,
        dir,
        q0,
        p0,
        spec.dt,
        2,
        spec.chunk,
        Stop::Q(spec.q_match),
        spec.max_span,
    )?;
    let Some(&(s, qc, pc)) = fine.iter().find(|r| r.1.abs() >= spec.q_match) else {
        return Err(SolverError::InvalidInput("painleve1: no matching point"));
    };
    let coarse = integrate(
        t0,
        dir,
        q0,
        p0,
        2.0 * spec.dt,
        1,
        spec.chunk,
        Stop::Time(s),
        spec.max_span,
    )?;
    let eps = coarse
        .iter()
        .find(|r| (r.0 - s).abs() <= 1e-9 * s)
        .map(|&(_, q2, p2)| ((qc - q2).abs() / qc.abs()).max((pc - p2).abs() / pc.abs()) / 15.0)
        .ok_or(SolverError::InvalidInput(
            "painleve1: the coarse run missed the matching time",
        ))?;
    let tc = t0 + dir * s;
    let guess = (tc + dir / qc.abs().sqrt(), 0.0);
    let ((ts, h), cnt) = fit_pole(
        tc,
        qc,
        pc,
        spec.order,
        guess,
        &fit_opts(lamellar_solvers::nonlinear::Globalization::BACKTRACKING),
    )?;
    let (fin, scale) = Laurent::new(ts, h, spec.order).finite_h(tc, qc, pc);
    Ok(PoleDatum {
        index: 0,
        ts,
        h,
        matching: (tc, qc, pc),
        eps,
        finite_h_plus_14h: fin + 14.0 * h,
        h_scale: scale,
        steps: (s / spec.dt).round() as u64,
        newton_iters: cnt.iters,
    })
}

/// The next pole from the pole `(ts0, h0)` in direction `dir` (`+1` or `-1`): restart from the series at `d0`.
pub fn next_pole(
    spec: &PoleSpec,
    ts0: f64,
    h0: f64,
    dir: f64,
) -> Result<PoleDatum, PdeError<Infallible>> {
    let d0 = dir * spec.d0;
    let (q0, p0) = Laurent::new(ts0, h0, spec.order).eval(d0);
    next_pole_from(spec, ts0 + d0, q0, p0, dir)
}

/// The trajectory from the seed: `n` poles in each direction, ordered `-1, -2, ..., -n, +1, ..., +n`.
pub fn track(spec: &PoleSpec, n: usize) -> Result<Vec<PoleDatum>, PdeError<Infallible>> {
    let (ts0, h0) = seed();
    let mut out = Vec::new();
    for dir in [-1.0, 1.0] {
        let (mut ts, mut h) = (ts0, h0);
        for j in 1..=n {
            let mut d = next_pole(spec, ts, h, dir)?;
            d.index = (dir as i32) * j as i32;
            ts = d.ts;
            h = d.h;
            out.push(d);
        }
    }
    Ok(out)
}

/// The oracle case id of the pole with signed index `j` (`pole_m1`, `pole_p2`, ...).
pub fn pole_case_id(j: i32) -> String {
    format!("pole_{}{}", if j < 0 { "m" } else { "p" }, j.abs())
}

/// The report of a trajectory against [`reference::POLES`]: per pole, the errors of `t*` and `h` with the oracle's
/// tolerances `10 A max(eps, 1e3 u)`, `eps` that of the pole's chain ([`chain_eps`]) (values only where the tolerance is vacuous, above `0.1 max(1, |ref|)`), and
/// the H invariant.
pub fn pole_report(data: &[PoleDatum]) -> CaseReport {
    let mut r = CaseReport::new("painleve1_poles");
    r.value(
        "eps_max",
        data.iter().fold(0.0f64, |a, d| a.max(d.eps)).max(EPS_FLOOR),
    );
    for d in data {
        let eps = chain_eps(data, d.index);
        let id = pole_case_id(d.index);
        let Some(rf) = reference::POLES.iter().find(|p| p.index == d.index) else {
            continue;
        };
        for (name, got, want, amp) in [("ts", d.ts, rf.ts, rf.amp_ts), ("h", d.h, rf.h, rf.amp_h)] {
            let err = (got - want).abs();
            let tol = 10.0 * amp * eps;
            if tol > 0.1 * want.abs().max(1.0) {
                r.value(&format!("{id}_{name}_err_unenforced"), err);
            } else {
                r.check(
                    &format!("{id}_{name}"),
                    err,
                    tol,
                    "10 A max(eps, 1e3 u): A the oracle's amplification of relative state errors into the datum",
                );
            }
        }
        r.check(
            &format!("{id}_finite_h_plus_14h"),
            d.finite_h_plus_14h.abs(),
            10.0 * eps * d.h_scale,
            "the finite part of H is -14 h: a difference of terms of size H_scale, to 10 max(eps, 1e3 u) H_scale",
        );
    }
    r
}

/// The stated relative accuracy of pole `index`: the largest leg estimate on the chain from the seed to it (the
/// poles of the same sign with `|index|` up to its own), at least `1e3 u`. The oracle's amplification `A_j` sums the
/// propagated errors of all legs of the chain, so each leg's error must be within this `eps`.
pub fn chain_eps(data: &[PoleDatum], index: i32) -> f64 {
    data.iter()
        .filter(|d| d.index.signum() == index.signum() && d.index.abs() <= index.abs())
        .fold(EPS_FLOOR, |a, d| a.max(d.eps))
}

// ------------------------------------------------------------------------------------------------ asymptotics

/// The coefficients `b_0 ..= b_n` of the tritronquée series `y ~ -sqrt(x/6) sum_m b_m x^(-5m/2)`, `x = -z`:
/// `2 b_m + sum_{i+j=m, i,j>=1} b_i b_j = -(1/sqrt 6) ((25 (m-1)^2 - 1) / 4) b_(m-1)`, `b_0 = 1`.
pub fn asym_coeffs(n: usize) -> Vec<f64> {
    let mut b = vec![1.0];
    let r6 = 1.0 / 6f64.sqrt();
    for m in 1..=n {
        let s: f64 = (1..m).map(|i| b[i] * b[m - i]).sum();
        let mm = (m - 1) as f64;
        let rhs = -r6 * (25.0 * mm * mm - 1.0) / 4.0 * b[m - 1];
        b.push((rhs - s) / 2.0);
    }
    b
}

/// `(y, dy/dz, smallest term)` of the optimally truncated series at `z` (principal branches; valid in
/// `|arg z| > 2 pi / 5`, for `|z|` large).
pub fn asym_eval(z: c64, b: &[f64]) -> (c64, c64, f64) {
    let x = -z;
    let w = x.powf(-2.5);
    let pref = -(x / 6.0).sqrt();
    let (mut s, mut ds) = (c64::new(0.0, 0.0), c64::new(0.0, 0.0));
    let mut best = f64::INFINITY;
    let mut wm = c64::new(1.0, 0.0);
    for (m, &bm) in b.iter().enumerate() {
        let term = wm * bm;
        if m > 2 && term.norm() > best {
            break;
        }
        if m > 0 {
            best = best.min(term.norm());
        }
        s += term;
        ds += term * (-2.5 * m as f64) / x;
        wm *= w;
    }
    let dydx = pref / (x * 2.0) * s + pref * ds;
    (pref * s, -dydx, best)
}

/// Dirichlet data of the imaginary-axis BVP: `g(sigma, L) = y_asym(i L sigma)` (the boundary data's "time" argument
/// carries the continuation parameter `L`).
#[derive(Clone, Debug)]
pub struct AsymBc {
    b: Vec<f64>,
}

impl Default for AsymBc {
    fn default() -> Self {
        Self { b: asym_coeffs(60) }
    }
}

impl BoundaryData<c64, 1> for AsymBc {
    fn value(&self, x: [f64; 1], l: f64) -> c64 {
        asym_eval(c64::new(0.0, l * x[0]), &self.b).0
    }
}

// ------------------------------------------------------------------------------------------------ the BVP

/// The parameters of case (b).
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct TritronqueeSpec {
    /// interior points on `sigma in (-1, 1)` (odd, so that `sigma = 0` is a point; default 2047)
    pub n: u64,
    /// the continuation range of the half-length `L` (default 2 to 8)
    pub l0: f64,
    /// the final half-length
    pub l1: f64,
    /// the first continuation step (default 0.5)
    pub dl0: f64,
    /// Newton's absolute tolerance on `|F|` (default 1e-7: the rounding floor of `F` is about `u |y| / h^2` per point)
    pub atol: f64,
}

impl Default for TritronqueeSpec {
    fn default() -> Self {
        Self {
            n: 2047,
            l0: 2.0,
            l1: 8.0,
            dl0: 0.5,
            atol: 1e-7,
        }
    }
}

impl TritronqueeSpec {
    /// The same with `n` points.
    #[must_use]
    pub fn with_n(mut self, n: u64) -> Self {
        self.n = n;
        self
    }
    /// The same with the continuation range `l0 .. l1`.
    #[must_use]
    pub fn with_range(mut self, l0: f64, l1: f64) -> Self {
        self.l0 = l0;
        self.l1 = l1;
        self
    }
    /// The grid on `sigma in [-1, 1]` (Dirichlet ends).
    pub fn grid(&self) -> Result<Grid<1>, PdeLocalError> {
        Grid::new([self.n], [-1.0], [1.0], [Boundary::Dirichlet])
    }
    /// Check the parameters.
    pub fn validate(&self) -> Result<(), PdeLocalError> {
        if self.n < 15
            || self.n.is_multiple_of(2)
            || !(self.l0 > 0.0 && self.l1 > self.l0 && self.dl0 > 0.0)
        {
            return Err(PdeLocalError::Invalid(
                "painleve1: odd n >= 15 and 0 < l0 < l1, dl0 > 0",
            ));
        }
        Ok(())
    }
    /// The grid index of `sigma = s / l1` for `s` a multiple of `(l1 / ((n + 1) / 2))`, if it is a point.
    pub fn index_of(&self, s: f64) -> Option<u64> {
        let half = (self.n + 1) as f64 / 2.0;
        let x = (s / self.l1 + 1.0) * half - 1.0;
        let k = x.round();
        ((x - k).abs() < 1e-9 && k >= 0.0 && k < self.n as f64).then_some(k as u64)
    }
}

/// The imaginary-axis BVP `F(y; L) = Δ_sigma y + b(L) + 6 L^2 y^2 + i L^3 sigma = 0` (module documentation).
pub struct Tritronquee {
    op: StencilOperator<c64, Laplacian<1>, AsymBc, 1>,
    sig: Vec<f64>,
    l: f64,
    b: Vec<c64>,
    d: Vec<c64>,
    h: f64,
}

impl Tritronquee {
    fn from_op(op: StencilOperator<c64, Laplacian<1>, AsymBc, 1>) -> Result<Self, PdeLocalError> {
        let op = op.with_ghost_rule(GhostRule::Extrapolate)?;
        let lay = op.layout().clone();
        let g = lay.grid().clone();
        let nl = lay.local_len();
        let lo = lay.local_box().lo[0] as i64;
        let sig = (0..nl).map(|k| g.coord(0, lo + k as i64)).collect();
        Ok(Self {
            op,
            sig,
            l: f64::NAN,
            b: vec![c64::new(0.0, 0.0); nl],
            d: vec![c64::new(0.0, 0.0); nl],
            h: g.h(0),
        })
    }
    /// The serial problem.
    pub fn serial(spec: &TritronqueeSpec) -> Result<Self, PdeLocalError> {
        spec.validate()?;
        let g = spec.grid()?;
        Self::from_op(StencilOperator::serial(
            g.clone(),
            Laplacian::new(&g, FdOrder::Fd4),
            AsymBc::default(),
        )?)
    }
    /// **Collective**: the distributed problem on `np` slabs.
    #[cfg(feature = "lamellar")]
    pub fn new(
        team: &std::sync::Arc<lamellar::LamellarTeam>,
        spec: &TritronqueeSpec,
        opts: crate::halo::GridHaloOpts,
    ) -> Result<Self, PdeError<Infallible>> {
        spec.validate()?;
        let g = spec.grid()?;
        let op = StencilOperator::new(
            team,
            g.clone(),
            crate::grid::BoxDecomp::slabs(team.num_pes()),
            Laplacian::new(&g, FdOrder::Fd4),
            AsymBc::default(),
            opts,
        )?;
        Ok(Self::from_op(op)?)
    }
    /// The layout.
    pub fn layout(&self) -> &GridLayout<1> {
        self.op.layout()
    }
    /// The per-PE tridiagonal block of the FD2 Jacobian `Δ_h^FD2 + diag(12 L^2 y)` at the last linearization.
    pub fn block_tridiag(&self) -> BlockTridiag {
        BlockTridiag::new(self.layout(), &self.d, 1.0 / (self.h * self.h))
    }
}

impl DistOperator for Tritronquee {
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

impl NonlinearProblem<c64> for Tritronquee {
    type Error = Infallible;
    fn residual(&mut self, y: &[c64], f: &mut [c64]) -> Result<(), Infallible> {
        self.op.apply(y, f)?;
        let (l2, l3) = (self.l * self.l, self.l * self.l * self.l);
        for i in 0..f.len() {
            f[i] += self.b[i] + y[i] * y[i] * (6.0 * l2) + c64::new(0.0, l3 * self.sig[i]);
        }
        Ok(())
    }
    fn linearize(&mut self, y: &[c64]) -> Result<(), Infallible> {
        let l2 = self.l * self.l;
        for (d, v) in self.d.iter_mut().zip(y) {
            *d = *v * (12.0 * l2);
        }
        Ok(())
    }
    fn apply_jacobian(&mut self, x: &[c64], y: &mut [c64]) -> Result<(), Infallible> {
        self.op.apply(x, y)?;
        for i in 0..y.len() {
            y[i] += self.d[i] * x[i];
        }
        Ok(())
    }
    fn jacobian_properties(&self) -> OpProps {
        OpProps::GENERAL
    }
    fn jacobian_diagonal(&self, d: &mut [c64]) -> Option<()> {
        self.op.diagonal(d)?;
        for (a, b) in d.iter_mut().zip(&self.d) {
            *a += *b;
        }
        Some(())
    }
}

impl ParamProblem<c64> for Tritronquee {
    fn set_param(&mut self, l: f64) -> Result<(), Infallible> {
        self.l = l;
        self.op.affine(l, &mut self.b)
    }
}

/// The per-PE block of a tridiagonal matrix (`off` off the diagonal, `diag_i = -2 off + d_i`), solved by the Thomas
/// algorithm on this PE's rows only (block Jacobi across PEs). A fixed preconditioner for GMRES.
#[derive(Clone, Debug)]
pub struct BlockTridiag {
    range: Range<u64>,
    glen: u64,
    // the LU factors: c'_i and 1 / (b_i - a c'_{i-1})
    cp: Vec<c64>,
    inv: Vec<c64>,
    off: f64,
}

impl BlockTridiag {
    fn new(lay: &GridLayout<1>, d: &[c64], off: f64) -> Self {
        let n = d.len();
        let mut cp = vec![c64::new(0.0, 0.0); n];
        let mut inv = vec![c64::new(0.0, 0.0); n];
        for i in 0..n {
            let b = d[i] + (-2.0 * off);
            let den = if i == 0 { b } else { b - cp[i - 1] * off };
            inv[i] = c64::new(1.0, 0.0) / den;
            cp[i] = inv[i] * off;
        }
        Self {
            range: lay.local_range(),
            glen: lay.global_len(),
            cp,
            inv,
            off,
        }
    }
}

impl DistOperator for BlockTridiag {
    fn global_len(&self) -> u64 {
        self.glen
    }
    fn local_range(&self) -> Range<u64> {
        self.range.clone()
    }
}

impl Preconditioner<c64> for BlockTridiag {
    type Error = Infallible;
    fn apply_inv(&mut self, r: &[c64], z: &mut [c64]) -> Result<(), Infallible> {
        let n = r.len();
        for i in 0..n {
            let prev = if i == 0 {
                c64::new(0.0, 0.0)
            } else {
                z[i - 1] * self.off
            };
            z[i] = (r[i] - prev) * self.inv[i];
        }
        for i in (0..n.saturating_sub(1)).rev() {
            let next = z[i + 1];
            z[i] -= self.cp[i] * next;
        }
        Ok(())
    }
}

/// The values of `u` at the global grid indices `idx`, on every PE (one all-reduce).
pub fn sample<C: Comm + ?Sized>(
    comm: &mut C,
    lay: &GridLayout<1>,
    u: &[c64],
    idx: &[u64],
) -> Result<Vec<c64>, PdeError<Infallible>> {
    let r = lay.local_range();
    let mut buf = vec![0.0; 2 * idx.len()];
    for (k, &i) in idx.iter().enumerate() {
        if let Some(g) = lay.global_index([i])
            && r.contains(&g)
        {
            let v = u[(g - r.start) as usize];
            buf[2 * k] = v.re;
            buf[2 * k + 1] = v.im;
        }
    }
    comm.allreduce_sum(&mut buf).map_err(SolverError::from)?;
    Ok((0..idx.len())
        .map(|k| c64::new(buf[2 * k], buf[2 * k + 1]))
        .collect())
}

/// The outputs of one BVP solve.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct BvpSolution {
    /// `y(0)`
    pub y0: c64,
    /// `y'(0) = dy/dz (0)`
    pub yp0: c64,
    /// `y(i s)` on `s = 0, 1/2, ..., < L` (the points that are grid points)
    pub imag: Vec<(f64, c64)>,
    /// accepted continuation steps
    pub steps: u64,
    /// rejected continuation steps
    pub rejected: u64,
    /// Newton iterations, summed
    pub newton_iters: u64,
    /// inner (GMRES) iterations, summed
    pub inner_iters: u64,
    /// this PE's block of the solution
    pub u: Vec<c64>,
}

/// The Newton options of the BVP: `rtol = 1e-12`, `atol`, Eisenstat-Walker, backtracking, GMRES(50) with at most
/// 400 inner iterations.
pub fn bvp_newton_opts(atol: f64) -> NewtonOpts {
    NewtonOpts::new(1e-12, 30)
        .with_atol(atol)
        .with_inner(LinearOpts::new(1e-4, 400))
}

/// **Collective**: continue the BVP from `L = l0` (initial guess `u`, zero if empty) to `l1` and sample the outputs.
pub fn solve_bvp<C: Comm + ?Sized>(
    p: &mut Tritronquee,
    comm: &mut C,
    spec: &TritronqueeSpec,
    opts: &ContinuationOpts,
) -> Result<BvpSolution, PdeError<Infallible>> {
    let lay = p.layout().clone();
    let mut u = vec![c64::new(0.0, 0.0); lay.local_len()];
    let o = continuation(
        p,
        comm,
        &mut u,
        opts,
        |p: &mut Tritronquee| Ok(p.block_tridiag()),
        None,
        |_, _, _| Ok(()),
    )
    .map_err(pde_error)?;
    let c = (spec.n - 1) / 2;
    let around = [c - 2, c - 1, c, c + 1, c + 2];
    let v = sample(comm, &lay, &u, &around)?;
    let h = lay.grid().h(0);
    let dyds = (v[0] - v[1] * 8.0 + v[3] * 8.0 - v[4]) / (12.0 * h);
    // z = i L sigma: dy/dz = dy/dsigma / (i L)
    let yp0 = dyds / c64::new(0.0, spec.l1);
    let mut pts = Vec::new();
    let mut k = 0;
    loop {
        let s = 0.5 * k as f64;
        if s >= spec.l1 {
            break;
        }
        if let Some(i) = spec.index_of(s) {
            pts.push((s, i));
        }
        k += 1;
    }
    let vals = sample(comm, &lay, &u, &pts.iter().map(|x| x.1).collect::<Vec<_>>())?;
    let cnt = &o.stats.counts;
    Ok(BvpSolution {
        y0: v[2],
        yp0,
        imag: pts.iter().map(|x| x.0).zip(vals).collect(),
        steps: o.result.accepted,
        rejected: cnt.rejected,
        newton_iters: cnt.newton_iters,
        inner_iters: cnt.inner_iters,
        u,
    })
}

/// The continuation options of [`run_tritronquee`]: from `l0` to `l1` with first step `dl0`, secant predictor,
/// steps between `1e-3` and `2`.
pub fn bvp_continuation_opts(spec: &TritronqueeSpec) -> ContinuationOpts {
    ContinuationOpts::new(spec.l0, spec.l1, spec.dl0, bvp_newton_opts(spec.atol))
        .with_predictor(Predictor::Secant)
        .with_dt_bounds(1e-3, 2.0)
}

/// The result of case (b).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct TritronqueeResult {
    /// the solution on the fine grid
    pub fine: BvpSolution,
    /// the stated relative accuracy: Richardson (FD4) from the grid with half the points, plus the boundary data's
    pub eps: f64,
    /// the Richardson part
    pub eps_grid: f64,
    /// the boundary-data part (100 times the smallest asymptotic term at `L`)
    pub eps_bc: f64,
    /// the report against [`reference::TRITRONQUEE`]
    pub report: CaseReport,
}

/// **Collective**: case (b) on `fine` (built from `spec`) and `coarse` (built from `spec.with_n((n - 1) / 2)`): the
/// continuation on both, the stated accuracy, and the report against the reference.
pub fn run_tritronquee<C: Comm + ?Sized>(
    fine: &mut Tritronquee,
    coarse: &mut Tritronquee,
    comm: &mut C,
    spec: &TritronqueeSpec,
) -> Result<TritronqueeResult, PdeError<Infallible>> {
    let cs = spec.clone().with_n((spec.n - 1) / 2);
    let f = solve_bvp(fine, comm, spec, &bvp_continuation_opts(spec))?;
    let c = solve_bvp(coarse, comm, &cs, &bvp_continuation_opts(&cs))?;
    let rel = |a: c64, b: c64| (a - b).norm() / a.norm().max(1.0) / 15.0;
    let mut eg = rel(f.y0, c.y0).max(rel(f.yp0, c.yp0));
    for ((s1, a), (s2, b)) in f.imag.iter().zip(&c.imag) {
        if s1 == s2 {
            eg = eg.max(rel(*a, *b));
        }
    }
    let (_, _, small) = asym_eval(c64::new(0.0, spec.l1), &asym_coeffs(60));
    let ebc = 100.0 * small;
    let eps = (eg + ebc).max(EPS_FLOOR);
    let rf = &reference::TRITRONQUEE;
    let mut r = CaseReport::new("painleve1_tritronquee");
    r.value("n", spec.n as f64)
        .value("L", spec.l1)
        .value("eps", eps)
        .value("eps_grid", eg)
        .value("eps_bc", ebc)
        .value("continuation_steps", f.steps as f64)
        .value("newton_iters", f.newton_iters as f64)
        .value("inner_iters", f.inner_iters as f64)
        .check(
            "y0",
            (f.y0 - c64::new(rf.y0, 0.0)).norm(),
            10.0 * rf.y0.abs().max(1.0) * eps,
            "10 max(1, |y(0)|) eps against the mpmath y(0)",
        )
        .check(
            "yp0",
            (f.yp0 - c64::new(rf.yp0, 0.0)).norm(),
            10.0 * rf.yp0.abs().max(1.0) * eps,
            "10 max(1, |y'(0)|) eps against the mpmath y'(0)",
        );
    let mut worst = 0.0f64;
    for (s, v) in &f.imag {
        if let Some(&(_, re, im)) = rf.imag.iter().find(|x| (x.0 - s).abs() < 1e-12) {
            let want = c64::new(re, im);
            worst = worst.max((v - want).norm() / (10.0 * want.norm().max(1.0) * eps));
        }
    }
    r.check(
        "imag_axis_err_over_tol",
        worst,
        1.0,
        "max over s of |y(i s) - ref| / (10 max(1, |ref|) eps)",
    );
    Ok(TritronqueeResult {
        fine: f,
        eps,
        eps_grid: eg,
        eps_bc: ebc,
        report: r,
    })
}

/// The real-axis profile `y(t), y'(t)` on `t = -20, -19.75, ..., 2` by RK4 (step `dt`) from `(y(0), y'(0))`, both
/// directions from 0 (serial). The order of [`reference::TRITRONQUEE_PROFILE_T`].
pub fn real_profile(
    y0: f64,
    yp0: f64,
    dt: f64,
) -> Result<Vec<(f64, f64, f64)>, PdeError<Infallible>> {
    let mut out = Vec::new();
    let back = integrate(0.0, -1.0, y0, yp0, dt, 1, 256, Stop::Time(20.0), 21.0)?;
    let fwd = integrate(0.0, 1.0, y0, yp0, dt, 1, 256, Stop::Time(2.0), 3.0)?;
    for &t in reference::TRITRONQUEE_PROFILE_T.iter() {
        if t == 0.0 {
            out.push((0.0, y0, yp0));
            continue;
        }
        let (rec, s) = if t < 0.0 { (&back, -t) } else { (&fwd, t) };
        let r = rec
            .iter()
            .find(|r| (r.0 - s).abs() <= 1e-9 * s)
            .ok_or(SolverError::InvalidInput("painleve1: profile point missed"))?;
        out.push((t, r.1, r.2));
    }
    Ok(out)
}

/// The tritronquée's first real pole from the BVP's `(y(0), y'(0))`: RK4 from `t = 0` (serial).
pub fn tritronquee_first_pole(
    spec: &PoleSpec,
    y0: f64,
    yp0: f64,
) -> Result<PoleDatum, PdeError<Infallible>> {
    next_pole_from(spec, 0.0, y0, yp0, 1.0)
}

/// What an oracle results file holds of case (b).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct TritronqueeOutputs<'a> {
    /// the BVP result
    pub bvp: &'a TritronqueeResult,
    /// the real profile ([`real_profile`])
    pub profile: &'a [(f64, f64, f64)],
    /// the first real pole ([`tritronquee_first_pole`])
    pub first_pole: &'a PoleDatum,
}

impl<'a> TritronqueeOutputs<'a> {
    /// The outputs of case (b).
    pub fn new(
        bvp: &'a TritronqueeResult,
        profile: &'a [(f64, f64, f64)],
        first_pole: &'a PoleDatum,
    ) -> Self {
        Self {
            bvp,
            profile,
            first_pole,
        }
    }
}

fn jnum(v: f64) -> String {
    if v.is_finite() {
        format!("{v:e}")
    } else {
        format!("\"{v}\"")
    }
}

fn jc(v: c64) -> String {
    format!("{{\"re\": {}, \"im\": {}}}", jnum(v.re), jnum(v.im))
}

/// The results file of `tools/oracles/painleve1/check.py` (one JSON object): the poles of case (a) and the outputs of
/// case (b), each case with its own stated `eps`. `implementation` is a JSON object (name, provider, PEs, ...).
pub fn oracle_results(
    implementation: &str,
    poles: &[PoleDatum],
    trit: Option<&TritronqueeOutputs<'_>>,
) -> String {
    let mut cases = Vec::new();
    for d in poles {
        cases.push(format!(
            "\"{}\": {{\"eps\": {}, \"ts\": {}, \"h\": {}, \"finite_H_plus_14h\": {}, \"H_scale\": {}}}",
            pole_case_id(d.index),
            jnum(chain_eps(poles, d.index)),
            jnum(d.ts),
            jnum(d.h),
            jnum(d.finite_h_plus_14h),
            jnum(d.h_scale)
        ));
    }
    if let Some(t) = trit {
        let e = t.bvp.eps;
        cases.push(format!(
            "\"tritronquee_origin\": {{\"eps\": {}, \"y0\": {}, \"yp0\": {}}}",
            jnum(e),
            jc(t.bvp.fine.y0),
            jc(t.bvp.fine.yp0)
        ));
        let idx: Vec<String> = t
            .bvp
            .fine
            .imag
            .iter()
            .map(|(s, _)| format!("{}", (s * 2.0).round() as u64))
            .collect();
        let val: Vec<String> = t.bvp.fine.imag.iter().map(|(_, v)| jc(*v)).collect();
        cases.push(format!(
            "\"tritronquee_imag_axis\": {{\"eps\": {}, \"y\": {{\"index\": [{}], \"value\": [{}]}}}}",
            jnum(e),
            idx.join(", "),
            val.join(", ")
        ));
        let ys: Vec<String> = t.profile.iter().map(|r| jnum(r.1)).collect();
        let yps: Vec<String> = t.profile.iter().map(|r| jnum(r.2)).collect();
        cases.push(format!(
            "\"tritronquee_real_profile\": {{\"eps\": {}, \"y\": [{}], \"yp\": [{}]}}",
            jnum(e),
            ys.join(", "),
            yps.join(", ")
        ));
        cases.push(format!(
            "\"tritronquee_first_pole\": {{\"eps\": {}, \"ts\": {}, \"h\": {}}}",
            jnum(e.max(t.first_pole.eps)),
            jnum(t.first_pole.ts),
            jnum(t.first_pole.h)
        ));
    }
    format!(
        "{{\"implementation\": {implementation},\n \"results\": {{\n  {}\n }}}}\n",
        cases.join(",\n  ")
    )
}

/// The report of case (b)'s real profile and first pole against the reference, with the oracle's tolerances
/// (`tol_per_eps max(eps, 1e3 u)`, which include the propagation from `y(0), y'(0)`).
pub fn real_report(eps: f64, profile: &[(f64, f64, f64)], pole: &PoleDatum) -> CaseReport {
    let e = eps.max(pole.eps).max(EPS_FLOOR);
    let mut worst = 0.0f64;
    for (k, r) in profile.iter().enumerate() {
        let (y, yp) = reference::TRITRONQUEE_PROFILE[k];
        let (ty, typ) = reference::TRITRONQUEE_PROFILE_TOL_PER_EPS[k];
        worst = worst
            .max((r.1 - y).abs() / (ty * eps.max(EPS_FLOOR)))
            .max((r.2 - yp).abs() / (typ * eps.max(EPS_FLOOR)));
    }
    let rf = &reference::TRITRONQUEE;
    let mut rep = CaseReport::new("painleve1_tritronquee_real");
    rep.value("eps", e)
        .check(
            "profile_err_over_tol",
            worst,
            1.0,
            "max over the profile of |got - ref| / (tol_per_eps max(eps, 1e3 u))",
        )
        .check(
            "first_pole_ts",
            (pole.ts - rf.pole_ts).abs(),
            rf.pole_tol_per_eps.0 * e,
            "tol_per_eps max(eps, 1e3 u), eps the larger of the BVP's and the leg's",
        )
        .check(
            "first_pole_h",
            (pole.h - rf.pole_h).abs(),
            rf.pole_tol_per_eps.1 * e,
            "tol_per_eps max(eps, 1e3 u)",
        );
    rep
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn laurent_coefficients_and_hamiltonian_identity() {
        let l = Laurent::new(-7.1, 0.3, 30);
        assert_eq!(l.coeff(-2), 1.0);
        for k in [-1, 0, 1] {
            assert_eq!(l.coeff(k), 0.0);
        }
        assert!((l.coeff(2) - 0.71).abs() < 1e-15);
        assert!((l.coeff(3) + 1.0 / 6.0).abs() < 1e-15);
        assert_eq!(l.coeff(4), 0.3);
        // the D^0 coefficient of H is -14 h
        let e = l.hamiltonian_series();
        assert!((e[6] + 14.0 * 0.3).abs() < 1e-13, "e0 = {}", e[6]);
        // the series solves the ODE: q'' - 6 q^2 - t ~ 0 near the pole
        let d = 0.1;
        let (q, _, pp) = Laurent::sum3(&l.c, d);
        assert!((pp - 6.0 * q * q - (-7.1 + d)).abs() < 1e-8 * q * q);
    }

    #[test]
    fn asymptotic_series_leading_terms() {
        let b = asym_coeffs(5);
        assert!((b[1] - 1.0 / (8.0 * 6f64.sqrt())).abs() < 1e-16);
        // y ~ -sqrt(-t/6) - 1/(48 t^2) on the negative real axis
        let t = -30.0;
        let (y, _, _) = asym_eval(c64::new(t, 0.0), &asym_coeffs(40));
        let lead = -(-t / 6.0f64).sqrt() - 1.0 / (48.0 * t * t);
        assert!((y.re - lead).abs() < 1e-6 && y.im.abs() < 1e-15);
    }
}
