//! Newton-Krylov and continuation (serial).
//!
//! - `-u'' + u^3 = f` (1D, Dirichlet, second differences): quadratic convergence with tight inner solves, the
//!   Eisenstat-Walker sequence recomputed from the recorded norms (bitwise), a resume from every iterate (bitwise),
//!   and JFNK reaching the same solution.
//! - Inner GMRES solves stopped at 2 iterations (NotConverged, used as they are): the recorded forcing terms are
//!   the achieved relative residuals (above the requested 1e-10, at most 1), and `jacobian_applies` equals the
//!   products the problem saw (the solver's initial and true residuals included).
//! - `atan(u) = 0` from far away: the full step diverges, backtracking and the nonmonotone search converge.
//! - Bratu `-u'' = lambda e^u` continued from `lambda = 0` to 3: second order in `h` against the analytic lower
//!   branch, and a bitwise resume with the constant predictor.

use lamellar_solvers::comm::SerialComm;
use lamellar_solvers::error::SolverError;
use lamellar_solvers::krylov::DistOperator;
use lamellar_solvers::linear::{Identity, Jacobi, LinearOpts, OpProps};
use lamellar_solvers::nonlinear::{
    ContCounts, ContinuationOpts, Forcing, Globalization, Jacobian, JacobianMode, NewtonCounts,
    NewtonFailure, NewtonOpts, NonlinearProblem, ParamProblem, Predictor, continuation,
    newton_krylov, parse_state,
};
use lamellar_solvers::outcome::Start;
use std::convert::Infallible;

/// A saved iterate and its checkpoint state entries.
type Snap = (Vec<f64>, Vec<(String, String)>);

/// `F(u) = A u / h^2 + c u^3 - lam e^u - f` on `n` interior points of (0, 1) (zero Dirichlet data).
struct Prob {
    n: usize,
    c: f64,
    lam: f64,
    f: Vec<f64>,
    // linearization: the diagonal of the nonlinear part's derivative
    d: Vec<f64>,
    // Jacobian products so far
    jprods: u64,
}

impl Prob {
    fn h2(&self) -> f64 {
        let h = 1.0 / (self.n as f64 + 1.0);
        h * h
    }
    fn lap(&self, x: &[f64], y: &mut [f64]) {
        let (n, h2) = (self.n, self.h2());
        for i in 0..n {
            let l = if i > 0 { x[i - 1] } else { 0.0 };
            let r = if i + 1 < n { x[i + 1] } else { 0.0 };
            y[i] = (2.0 * x[i] - l - r) / h2;
        }
    }
}

impl DistOperator for Prob {
    fn global_len(&self) -> u64 {
        self.n as u64
    }
    fn local_range(&self) -> std::ops::Range<u64> {
        0..self.n as u64
    }
}

impl NonlinearProblem<f64> for Prob {
    type Error = Infallible;
    fn residual(&mut self, u: &[f64], r: &mut [f64]) -> Result<(), Infallible> {
        self.lap(u, r);
        for i in 0..self.n {
            r[i] += self.c * u[i].powi(3) - self.lam * u[i].exp() - self.f[i];
        }
        Ok(())
    }
    fn linearize(&mut self, u: &[f64]) -> Result<(), Infallible> {
        for i in 0..self.n {
            self.d[i] = 3.0 * self.c * u[i] * u[i] - self.lam * u[i].exp();
        }
        Ok(())
    }
    fn apply_jacobian(&mut self, x: &[f64], y: &mut [f64]) -> Result<(), Infallible> {
        self.jprods += 1;
        self.lap(x, y);
        for i in 0..self.n {
            y[i] += self.d[i] * x[i];
        }
        Ok(())
    }
    fn jacobian_properties(&self) -> OpProps {
        OpProps::SPD
    }
    fn jacobian_diagonal(&self, d: &mut [f64]) -> Option<()> {
        let h2 = self.h2();
        for i in 0..self.n {
            d[i] = 2.0 / h2 + self.d[i];
        }
        Some(())
    }
}

impl ParamProblem<f64> for Prob {
    fn set_param(&mut self, t: f64) -> Result<(), Infallible> {
        self.lam = t;
        Ok(())
    }
}

/// `-u'' + u^3 = f` with the discrete solution `u* = 3 sin(pi x) + x(1 - x)` (f is computed from it).
fn cubic(n: usize) -> (Prob, Vec<f64>) {
    let pi = std::f64::consts::PI;
    let h = 1.0 / (n as f64 + 1.0);
    let us: Vec<f64> = (1..=n)
        .map(|i| {
            let x = i as f64 * h;
            3.0 * (pi * x).sin() + x * (1.0 - x)
        })
        .collect();
    let mut p = Prob {
        n,
        c: 1.0,
        lam: 0.0,
        f: vec![0.0; n],
        d: vec![0.0; n],
        jprods: 0,
    };
    let mut f = vec![0.0; n];
    p.residual(&us, &mut f).unwrap();
    p.f = f;
    (p, us)
}

fn jacobi(p: &mut Prob) -> Result<Jacobi<f64>, lamellar_solvers::linear::LinearError<Infallible>> {
    Jacobi::new(&Jacobian(&mut *p)).map_err(SolverError::widen)
}

fn max_err(a: &[f64], b: &[f64]) -> f64 {
    a.iter()
        .zip(b)
        .map(|(x, y)| (x - y).abs())
        .fold(0.0, f64::max)
}

/// From `u* + 0.5 sin(3 pi x)` with inner solves to 1e-13 (the Newton step is exact to far below the outer
/// errors): (a) `C_k = |F_{k+1}| / |F_k|^2` stays bounded (max / min <= 20; quadratic convergence means a constant
/// `C`, linear convergence would make it grow like `1 / |F_k|`); (b) in the asymptotic range (`|F_{k-1}| <= 0.1
/// |F_0|`, and `|F_{k+1}| >= 1e-9 |F_0|`, far above the rounding floor `eps |A| |u|`, about 3e-11 = 1e-13 |F_0|
/// here) the order estimates `log(|F_{k+1}| / |F_k|) / log(|F_k| / |F_{k-1}|)` are >= 1.8 (2 is Newton's).
#[test]
fn newton_converges_quadratically() {
    let n = 63;
    let (mut p, us) = cubic(n);
    let opts = NewtonOpts::new(1e-11, 30)
        .with_forcing(Forcing::Constant(1e-13))
        .with_globalization(Globalization::None)
        .with_inner(LinearOpts::new(1e-13, 500));
    let h = 1.0 / (n as f64 + 1.0);
    let mut u: Vec<f64> = (0..n)
        .map(|i| us[i] + 0.5 * (3.0 * std::f64::consts::PI * (i + 1) as f64 * h).sin())
        .collect();
    let o = newton_krylov(
        &mut p,
        &mut SerialComm,
        &mut u,
        &opts,
        jacobi,
        None,
        |_, _, _| Ok(()),
    )
    .unwrap();
    let f = &o.stats.counts.fnorms;
    assert!(o.result.iters >= 3, "{f:?}");
    // the discrete solution to 1e-11 |F0| / lambda_min(J) (lambda_min >= pi^2)
    assert!(
        max_err(&u, &us) <= 1e-11 * f[0] / 9.0,
        "{}",
        max_err(&u, &us)
    );
    let floor = 1e-9 * f[0];
    let cs: Vec<f64> = (0..f.len() - 1)
        .filter(|&k| f[k + 1] >= floor)
        .map(|k| f[k + 1] / (f[k] * f[k]))
        .collect();
    assert!(cs.len() >= 2, "{f:?}");
    let (cmin, cmax) = cs
        .iter()
        .fold((f64::INFINITY, 0.0f64), |(a, b), &c| (a.min(c), b.max(c)));
    assert!(cmax / cmin <= 20.0, "C_k {cs:?} from {f:?}");
    let mut checked = 0;
    for k in 1..f.len() - 1 {
        if f[k + 1] < floor {
            break;
        }
        if f[k - 1] > 0.1 * f[0] {
            continue;
        }
        let order = (f[k + 1] / f[k]).ln() / (f[k] / f[k - 1]).ln();
        assert!(order >= 1.8, "order {order} at {k}: {f:?}");
        checked += 1;
    }
    assert!(checked >= 1, "{f:?}");
}

/// The default Eisenstat-Walker forcing terms equal the documented formula applied to the recorded norms (bitwise:
/// the same operations), the run converges, and a resume from every iterate reproduces the iterate, the counters
/// and the final `u` bitwise.
#[test]
fn eisenstat_walker_sequence_and_bitwise_resume() {
    let n = 63;
    let (mut p, us) = cubic(n);
    let opts = NewtonOpts::default().with_inner(LinearOpts::new(1e-4, 500));
    let mut u = vec![0.0; n];
    let mut saved: Vec<Snap> = Vec::new();
    let o = newton_krylov(
        &mut p,
        &mut SerialComm,
        &mut u,
        &opts,
        jacobi,
        None,
        |_, _, s| {
            saved.push((s.u.to_vec(), s.counts.to_state(&s.cursor)));
            Ok(())
        },
    )
    .unwrap();
    let c = &o.stats.counts;
    assert!(max_err(&u, &us) <= 1e-10 * c.fnorms[0] / 9.0);
    // EW choice 2 with gamma 0.9, alpha 2, eta_max 0.9, eta_0 1e-4
    let target = 1e-10 * c.fnorms[0];
    for k in 0..c.forcing.len() {
        let want = if k == 0 {
            1e-4
        } else {
            let mut e = 0.9 * (c.fnorms[k] / c.fnorms[k - 1]).powf(2.0);
            let sg = 0.9 * c.forcing[k - 1].powf(2.0);
            if sg > 0.1 {
                e = e.max(sg);
            }
            e = e.min(0.9);
            e = e.max(0.5 * target / c.fnorms[k]);
            e.min(0.9)
        };
        assert_eq!(c.forcing[k].to_bits(), want.to_bits(), "eta_{k}");
        assert!(c.forcing[k] > 0.0 && c.forcing[k] <= 0.9);
    }
    assert!(c.steps.iter().all(|&s| s > 0.0 && s <= 1.0));
    for (ui, state) in &saved {
        let start: Start<_, NewtonCounts> = parse_state(state).unwrap();
        let (mut q, _) = cubic(n);
        let mut v = ui.clone();
        let r = newton_krylov(
            &mut q,
            &mut SerialComm,
            &mut v,
            &opts,
            jacobi,
            Some(start),
            |_, _, _| Ok(()),
        )
        .unwrap();
        assert!(r.resumed);
        assert!(v.iter().zip(&u).all(|(a, b)| a.to_bits() == b.to_bits()));
        assert!(r.stats.counts.bitwise_eq(c));
        assert_eq!(r.result.fnorm.to_bits(), o.result.fnorm.to_bits());
    }
}

/// JFNK (finite-difference products, eps = 1e-7) reaches the same discrete solution: tolerance 1e-10 |F0| /
/// lambda_min plus the difference error of the inner solves, which only changes the path.
#[test]
fn jfnk_agrees_with_the_analytic_jacobian() {
    let n = 63;
    let (mut p, us) = cubic(n);
    let opts = NewtonOpts::default()
        .with_jacobian(JacobianMode::FiniteDifference { eps: 1e-7 })
        .with_inner(LinearOpts::new(1e-4, 500));
    let mut u = vec![0.0; n];
    let o = newton_krylov(
        &mut p,
        &mut SerialComm,
        &mut u,
        &opts,
        jacobi,
        None,
        |_, _, _| Ok(()),
    )
    .unwrap();
    let c = &o.stats.counts;
    assert!(max_err(&u, &us) <= 1e-10 * c.fnorms[0] / 9.0);
    // every product costs one residual evaluation
    assert!(c.residual_evals >= c.jacobian_applies);
}

/// `atan(u_i) = 0` from `u_i = 3`: Newton's full step overshoots and diverges (|u| grows since 3 > 1.39, the
/// 2-cycle point), backtracking and the nonmonotone search converge to 0.
#[test]
fn line_searches_globalize_atan() {
    struct Atan {
        n: usize,
        d: Vec<f64>,
    }
    impl DistOperator for Atan {
        fn global_len(&self) -> u64 {
            self.n as u64
        }
        fn local_range(&self) -> std::ops::Range<u64> {
            0..self.n as u64
        }
    }
    impl NonlinearProblem<f64> for Atan {
        type Error = Infallible;
        fn residual(&mut self, u: &[f64], r: &mut [f64]) -> Result<(), Infallible> {
            for (ri, ui) in r.iter_mut().zip(u) {
                *ri = ui.atan();
            }
            Ok(())
        }
        fn linearize(&mut self, u: &[f64]) -> Result<(), Infallible> {
            for (di, ui) in self.d.iter_mut().zip(u) {
                *di = 1.0 / (1.0 + ui * ui);
            }
            Ok(())
        }
        fn apply_jacobian(&mut self, x: &[f64], y: &mut [f64]) -> Result<(), Infallible> {
            for i in 0..self.n {
                y[i] = self.d[i] * x[i];
            }
            Ok(())
        }
    }
    let n = 4;
    let ident = |p: &mut Atan| Ok(Identity::new(&*p));
    let run = |g: Globalization| {
        let mut p = Atan { n, d: vec![0.0; n] };
        let mut u = vec![3.0; n];
        let opts = NewtonOpts::new(1e-12, 40)
            .with_globalization(g)
            .with_forcing(Forcing::Constant(1e-12));
        let r = newton_krylov(
            &mut p,
            &mut SerialComm,
            &mut u,
            &opts,
            ident,
            None,
            |_, _, _| Ok(()),
        );
        (r, u)
    };
    let (r, _) = run(Globalization::None);
    assert!(
        matches!(
            r,
            Err(SolverError::Method(
                NewtonFailure::NonFinite { .. }
                    | NewtonFailure::NotConverged { .. }
                    | NewtonFailure::Inner { .. }
            ))
        ),
        "{r:?}"
    );
    for g in [
        Globalization::BACKTRACKING,
        Globalization::Nonmonotone {
            window: 3,
            c: 1e-4,
            min_step: 1e-8,
        },
    ] {
        let (r, u) = run(g);
        let o = r.unwrap();
        // |atan(u)| <= 1e-12 * |F0| => |u| about that
        assert!(u.iter().all(|x| x.abs() <= 1e-11), "{g:?}: {u:?}");
        assert!(o.stats.counts.steps.iter().any(|&s| s < 1.0), "{g:?}");
    }
}

/// The analytic lower branch of `-u'' = lambda e^u`, `u(0) = u(1) = 0`: `u = -2 ln(cosh((x - 1/2) theta / 2) /
/// cosh(theta / 4))` with `theta = sqrt(2 lambda) cosh(theta / 4)` (the smaller root, by fixed-point iteration from 0).
fn bratu_exact(lam: f64, n: usize) -> Vec<f64> {
    let mut th = 0.0f64;
    for _ in 0..200 {
        th = (2.0 * lam).sqrt() * (th / 4.0).cosh();
    }
    let h = 1.0 / (n as f64 + 1.0);
    (1..=n)
        .map(|i| {
            let x = i as f64 * h;
            -2.0 * (((x - 0.5) * th / 2.0).cosh() / (th / 4.0).cosh()).ln()
        })
        .collect()
}

fn bratu(n: usize) -> Prob {
    Prob {
        n,
        c: 0.0,
        lam: 0.0,
        f: vec![0.0; n],
        d: vec![0.0; n],
        jprods: 0,
    }
}

/// Continuation in `lambda` from 0 to 3 (the fold is at 3.51): the final solution is second order in `h`
/// (`2 +- 0.2`: the error is `C h^2` plus a Newton tolerance of 1e-10, far below) against the analytic branch on
/// n = 15, 31, 63; the Jacobian `A/h^2 - lambda e^u` stays SPD on the lower branch.
#[test]
fn bratu_continuation_is_second_order() {
    let mut errs = Vec::new();
    for n in [15, 31, 63] {
        let mut p = bratu(n);
        let newton = NewtonOpts::new(1e-10, 30).with_atol(1e-10);
        let opts = ContinuationOpts::new(0.0, 3.0, 0.5, newton);
        let mut u = vec![0.0; n];
        let mut ts = Vec::new();
        let o = continuation(
            &mut p,
            &mut SerialComm,
            &mut u,
            &opts,
            jacobi,
            None,
            |_, _, s| {
                ts.push(s.cursor.t);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(o.result.t, 3.0);
        assert_eq!(ts.first(), Some(&0.0));
        assert_eq!(ts.last(), Some(&3.0));
        errs.push(max_err(&u, &bratu_exact(3.0, n)));
    }
    for w in errs.windows(2) {
        let order = (w[0] / w[1]).log2();
        assert!((1.8..=2.2).contains(&order), "order {order} from {errs:?}");
    }
}

/// With the constant predictor every accepted point depends only on the cursor and `u`, so a resume from each
/// reproduces the final `u` and counters bitwise. (The secant predictor also needs the previous point, which a
/// resume does not have: tier 2.)
#[test]
fn continuation_resume_is_bitwise() {
    let n = 31;
    let newton = NewtonOpts::new(1e-10, 30).with_atol(1e-10);
    let opts = ContinuationOpts::new(0.0, 3.0, 0.5, newton).with_predictor(Predictor::Constant);
    let mut p = bratu(n);
    let mut u = vec![0.0; n];
    let mut saved = Vec::new();
    let o = continuation(
        &mut p,
        &mut SerialComm,
        &mut u,
        &opts,
        jacobi,
        None,
        |_, _, s| {
            saved.push((s.u.to_vec(), s.counts.to_state(&s.cursor)));
            Ok(())
        },
    )
    .unwrap();
    assert!(saved.len() >= 3);
    for (ui, state) in &saved {
        let start = ContCounts::parse_state(state).unwrap();
        let mut q = bratu(n);
        let mut v = ui.clone();
        let r = continuation(
            &mut q,
            &mut SerialComm,
            &mut v,
            &opts,
            jacobi,
            Some(start),
            |_, _, _| Ok(()),
        )
        .unwrap();
        assert!(v.iter().zip(&u).all(|(a, b)| a.to_bits() == b.to_bits()));
        assert!(r.stats.counts.bitwise_eq(&o.stats.counts));
    }
}

#[test]
fn inexact_inner_solves_record_the_achieved_forcing_and_every_product() {
    let n = 63;
    let (mut p, _) = cubic(n);
    let opts = NewtonOpts::new(1e-12, 6)
        .with_forcing(Forcing::Constant(1e-10))
        .with_globalization(Globalization::None)
        .with_inner(LinearOpts::new(1e-10, 2));
    let mut u = vec![0.0; n];
    let mut seen = Vec::new();
    let _ = newton_krylov(
        &mut p,
        &mut SerialComm,
        &mut u,
        &opts,
        |p: &mut Prob| Ok(Identity::new(&*p)),
        None,
        |p, _, s| {
            seen.push((
                p.jprods,
                s.counts.jacobian_applies,
                s.counts.forcing.clone(),
            ));
            Ok(())
        },
    );
    assert!(seen.len() >= 3, "{} iterations", seen.len());
    for (prods, applies, forcing) in &seen {
        assert_eq!(prods, applies, "jacobian_applies vs the products");
        assert!(
            forcing.iter().all(|&e| e > 1e-10 && e <= 1.0),
            "forcing {forcing:?}"
        );
    }
    // more than the two Krylov iterations per inner solve: the residual products are counted too
    let (_, applies, forcing) = &seen[seen.len() - 1];
    assert!(*applies > 2 * forcing.len() as u64, "{applies}");
}
