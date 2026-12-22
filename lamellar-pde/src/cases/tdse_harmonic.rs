//! Case 1: `i du/dt = H u`, `H = -1/2 Δ + V`, `V = ω^2 |x|^2 / 2`, on the periodic box `[-L/2, L/2)^D`, from the
//! displaced ground state (a coherent state, `K = 0`), which stays a Gaussian:
//!
//! ```text
//! u(x, t) = prod_d (ω/π)^{1/4} exp(-ω s_d^2 / 2 + i p_d s_d) · exp(i θ(t)),
//!     s_d = x_d - a_d cos ωt,   p_d = -a_d ω sin ωt,   θ(t) = -D ω t / 2 - |a|^2 ω sin(2ωt) / 4.
//! ```
//!
//! # References and rules (S8)
//!
//! - **Spatial error:** against the exact `u` (the coherent state). The semi-discrete propagator is unitary, so
//!   the spatial error obeys `|e(t)| <= ∫_0^t |τ(s)| ds <= t max_s |τ(s)|` with the truncation residual
//!   `τ(s) = H_h u(s) - (H u)(s)`, which [`spatial_bound`] evaluates on the grid (the analytic `H u` is
//!   [`h_exact`]). Norms are relative grid norms (`|e| / |u|`). Under refinement the error falls as `h^2` (FD2) or
//!   `h^4` (FD4).
//! - **Time error:** against a Lanczos run with `tol = 1e-13` on the same grid (the time reference for CN and
//!   Lanczos), so the time and space errors are separated.
//! - **Box rule:** `ω (L - 2 max |a_d|)^2 >= 75` ([`Spec::validate`]): the Gaussian is below `exp(-75/8) ≈ 8e-5` of
//!   its peak at the box edge, and the periodic wrap of `V` is invisible to it. The defaults keep it far above that.
//!   That level is also a floor on the spatial error ([`edge_amplitude`]): for a target accuracy below it, enlarge
//!   the box until the edge amplitude is below the target.

#![forbid(unsafe_code)]

use crate::error::{PdeError, PdeLocalError};
use crate::grid::{Boundary, Grid, GridLayout};
use crate::stencil::FdOrder;
use lamellar_solvers::c64;
use lamellar_solvers::comm::Comm;
use lamellar_solvers::linear::LinearOperator;
use std::convert::Infallible;

/// The edge amplitude of [`Spec::validate`]'s box rule: `exp(-75 / 8)`, about 8.5e-5.
pub const BOX_RULE_EDGE: f64 = 8.481_823_524_646_916e-5;

/// The amplitude, relative to the peak, at the nearest box edge of a Gaussian of width `max(s, 1/s) / sqrt(ω)` (a
/// coherent state for `s = 1`, a squeezed one otherwise) whose centre moves within `|x_d| <= a_max` in the box
/// `[-L/2, L/2)`: `exp(-ω (L/2 - a_max)^2 / (2 max(s, 1/s)^2))` (1 if the centre reaches the edge).
///
/// The periodic box truncates the state at about this level, which sets a floor on any discretization error: with
/// FD4 the observed order collapses once the error reaches it (on the rule's boundary, `edge_amplitude =
/// BOX_RULE_EDGE`, about 3e-5 at n = 128). Choose `L` so that this is below the target accuracy; `Spec::validate`
/// only enforces `BOX_RULE_EDGE`, and [`crate::disc::Schrodinger`] (a general operator) checks nothing.
pub fn edge_amplitude(omega: f64, l: f64, a_max: f64, s: f64) -> f64 {
    let free = 0.5 * l - a_max.abs();
    let w = s.abs().max(1.0 / s.abs());
    if free <= 0.0 || !w.is_finite() {
        return 1.0;
    }
    (-omega * free * free / (2.0 * w * w)).exp()
}

/// The specification of a case-1 run.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Spec<const D: usize> {
    /// points per dimension
    pub n: u64,
    /// box length
    pub l: f64,
    /// trap frequency
    pub omega: f64,
    /// initial displacement
    pub a: [f64; D],
    /// finite-difference order
    pub order: FdOrder,
    /// final time
    pub t_end: f64,
    /// output times: `t_end k / n_out`, `k = 0 ..= n_out`
    pub n_out: usize,
    /// Crank-Nicolson step (a divisor of `t_end / n_out`)
    pub dt: f64,
    /// Lanczos basis size
    pub m: usize,
    /// Lanczos tolerance per step
    pub tol: f64,
}

impl<const D: usize> Spec<D> {
    /// `n` points per dimension in a box of length `l`, frequency `omega`, displacement `a`; to a quarter period
    /// (`t_end = π / (2ω)`) with 4 outputs, CN step `t_end / 400`, Lanczos `m = 30`, `tol = 1e-13`.
    pub fn new(n: u64, l: f64, omega: f64, a: [f64; D], order: FdOrder) -> Self {
        let t_end = std::f64::consts::PI / (2.0 * omega);
        Self {
            n,
            l,
            omega,
            a,
            order,
            t_end,
            n_out: 4,
            dt: t_end / 400.0,
            m: 30,
            tol: 1e-13,
        }
    }
    /// Set the final time and the number of outputs (and the CN step to `t_end / (100 n_out)`).
    #[must_use]
    pub fn with_times(mut self, t_end: f64, n_out: usize) -> Self {
        self.t_end = t_end;
        self.n_out = n_out.max(1);
        self.dt = t_end / (100.0 * self.n_out as f64);
        self
    }
    /// Set the CN step.
    #[must_use]
    pub fn with_dt(mut self, dt: f64) -> Self {
        self.dt = dt;
        self
    }
    /// Set the Lanczos options.
    #[must_use]
    pub fn with_lanczos(mut self, m: usize, tol: f64) -> Self {
        self.m = m;
        self.tol = tol;
        self
    }
    /// Check the parameters and the box rule.
    pub fn validate(&self) -> Result<(), PdeLocalError> {
        if self.n < 8 || !(self.l > 0.0 && self.omega > 0.0 && self.t_end > 0.0 && self.dt > 0.0) {
            return Err(PdeLocalError::Invalid(
                "tdse_harmonic: n >= 8 and positive l, omega, t_end, dt",
            ));
        }
        let amax = self.a.iter().fold(0.0f64, |m, v| m.max(v.abs()));
        let free = self.l - 2.0 * amax;
        // omega free^2 >= 75, that is an edge amplitude <= exp(-75/8) (rounding margin for the boundary case)
        if !(free > 0.0
            && edge_amplitude(self.omega, self.l, amax, 1.0) <= BOX_RULE_EDGE * (1.0 + 1e-12))
        {
            return Err(PdeLocalError::Invalid(
                "tdse_harmonic: the box rule omega (L - 2 max|a|)^2 >= 75 fails",
            ));
        }
        let per = self.t_end / self.n_out as f64 / self.dt;
        if (per - per.round()).abs() > 1e-9 * per {
            return Err(PdeLocalError::Invalid(
                "tdse_harmonic: dt must divide t_end / n_out",
            ));
        }
        Ok(())
    }
    /// The grid.
    pub fn grid(&self) -> Result<Grid<D>, PdeLocalError> {
        Grid::cube(self.n, -self.l / 2.0, self.l / 2.0, Boundary::Periodic)
    }
    /// The output times.
    pub fn times(&self) -> Vec<f64> {
        (0..=self.n_out)
            .map(|k| {
                // multiples of dt exactly
                let steps = (self.t_end / self.n_out as f64 / self.dt).round() * k as f64;
                steps * self.dt
            })
            .collect()
    }
    /// The potential.
    pub fn potential(&self) -> impl Fn([f64; D]) -> f64 + use<D> {
        let w2 = self.omega * self.omega;
        move |x: [f64; D]| 0.5 * w2 * x.iter().map(|v| v * v).sum::<f64>()
    }
    /// The specification as checkpoint identity / record entries (keys `case_*`, floats as hex bit patterns).
    pub fn entries(&self) -> Vec<(String, String)> {
        let hx = |v: f64| format!("{:016x}", v.to_bits());
        vec![
            ("case_name".into(), "tdse_harmonic".into()),
            ("case_n".into(), self.n.to_string()),
            ("case_l".into(), hx(self.l)),
            ("case_omega".into(), hx(self.omega)),
            (
                "case_a".into(),
                self.a.iter().map(|v| hx(*v)).collect::<Vec<_>>().join(","),
            ),
            (
                "case_order".into(),
                match self.order {
                    FdOrder::Fd2 => "fd2".into(),
                    FdOrder::Fd4 => "fd4".into(),
                },
            ),
        ]
    }
    /// The specification as JSON.
    pub fn to_json(&self) -> String {
        format!(
            "{{\"case\":\"tdse_harmonic\",\"d\":{},\"n\":{},\"l\":{},\"omega\":{},\"a\":[{}],\"order\":\"{:?}\",\"t_end\":{},\"n_out\":{},\"dt\":{},\"m\":{},\"tol\":{}}}",
            D,
            self.n,
            self.l,
            self.omega,
            self.a
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join(","),
            self.order,
            self.t_end,
            self.n_out,
            self.dt,
            self.m,
            self.tol
        )
    }
}

/// The coherent state `u(x, t)` of the case ([`coherent_state`] with the spec's `ω` and displacement).
pub fn exact<const D: usize>(spec: &Spec<D>, x: [f64; D], t: f64) -> c64 {
    coherent_state(spec.omega, spec.a, x, t)
}

/// The coherent state of the harmonic trap `V = ω^2 |x|^2 / 2` displaced by `a` at `t = 0` (from rest), at `(x, t)`:
/// the formula of the module documentation (normalized on the whole space). A reference for any domain large
/// enough that the state is negligible at its edge ([`edge_amplitude`]).
pub fn coherent_state<const D: usize>(omega: f64, a: [f64; D], x: [f64; D], t: f64) -> c64 {
    let w = omega;
    let (c, s) = ((w * t).cos(), (w * t).sin());
    let norm = (w / std::f64::consts::PI).powf(0.25);
    let mut re_exp = 0.0;
    let mut ph = 0.0;
    let mut a2 = 0.0;
    for d in 0..D {
        let sd = x[d] - a[d] * c;
        let p = -a[d] * w * s;
        re_exp += -w * sd * sd / 2.0;
        ph += p * sd;
        a2 += a[d] * a[d];
    }
    let theta = -(D as f64) * w * t / 2.0 - a2 * w * (2.0 * w * t).sin() / 4.0;
    c64::from_polar(norm.powi(D as i32) * re_exp.exp(), ph + theta)
}

/// A normalized Gaussian wave packet `prod_d (ω/π)^{1/4} exp(-ω (x_d - x0_d)^2 / 2 + i p0_d (x_d - x0_d))` (width
/// `1 / sqrt(ω)`, centre `x0`, momentum `p0`): an initial state; with `p0 = 0` it is [`coherent_state`] at `t = 0`
/// for `a = x0`.
pub fn gaussian_state<const D: usize>(omega: f64, x0: [f64; D], p0: [f64; D], x: [f64; D]) -> c64 {
    let norm = (omega / std::f64::consts::PI).powf(0.25);
    let mut re_exp = 0.0;
    let mut ph = 0.0;
    for d in 0..D {
        let sd = x[d] - x0[d];
        re_exp += -omega * sd * sd / 2.0;
        ph += p0[d] * sd;
    }
    c64::from_polar(norm.powi(D as i32) * re_exp.exp(), ph)
}

/// `(H u)(x, t)` of the coherent state, analytically: `u · sum_d (i ω p_d s_d + ω^2 s_d x_{c,d} + p_d^2 / 2 + ω / 2
/// + ω^2 x_{c,d}^2 / 2)`.
pub fn h_exact<const D: usize>(spec: &Spec<D>, x: [f64; D], t: f64) -> c64 {
    let w = spec.omega;
    let (c, s) = ((w * t).cos(), (w * t).sin());
    let mut f = c64::new(0.0, 0.0);
    for d in 0..D {
        let xc = spec.a[d] * c;
        let sd = x[d] - xc;
        let p = -spec.a[d] * w * s;
        f += c64::new(
            w * w * sd * xc + p * p / 2.0 + w / 2.0 + w * w * xc * xc / 2.0,
            w * p * sd,
        );
    }
    exact(spec, x, t) * f
}

/// This PE's block of the exact state at `t`.
pub fn fill_exact<const D: usize>(
    layout: &GridLayout<D>,
    spec: &Spec<D>,
    t: f64,
    out: &mut [c64],
) -> Result<(), PdeLocalError> {
    crate::grid::field::fill(layout, out, |x| exact(spec, x, t))
}

/// **Collective.** The a-priori spatial error bound at time `t`: `t · max_k |τ(s_k)| / |u|` over `samples` equally
/// spaced `s_k` in `[0, t]` (endpoints included), times 1.1 for the sampling of the maximum. `h` is the discrete
/// `H_h` on `layout`.
pub fn spatial_bound<Op, C, const D: usize>(
    h: &mut Op,
    comm: &mut C,
    layout: &GridLayout<D>,
    spec: &Spec<D>,
    t: f64,
    samples: usize,
) -> Result<f64, PdeError<Infallible>>
where
    Op: LinearOperator<c64, Error = Infallible> + ?Sized,
    C: Comm + ?Sized,
{
    let n = lamellar_solvers::layout::DistOperator::local_len(layout);
    let (mut u, mut hu, mut href) = (
        vec![c64::new(0.0, 0.0); n],
        vec![c64::new(0.0, 0.0); n],
        vec![c64::new(0.0, 0.0); n],
    );
    let mut worst = 0.0f64;
    let k = samples.max(2);
    for q in 0..k {
        let s = t * q as f64 / (k - 1) as f64;
        fill_exact(layout, spec, s, &mut u)?;
        crate::grid::field::fill(layout, &mut href, |x| h_exact(spec, x, s))?;
        let _ = h.apply(&u, &mut hu);
        let (d, nu) = crate::report::diff_norms(comm, &hu, &href)?;
        let mut nn = [u.iter().map(|z| z.norm_sqr()).sum::<f64>()];
        comm.allreduce_sum(&mut nn)?;
        let _ = nu;
        worst = worst.max(d / nn[0].sqrt());
    }
    Ok(1.1 * t * worst)
}
