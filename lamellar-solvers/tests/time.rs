//! The θ-method and `time::compare` (serial): Crank-Nicolson's second order in `dt` against the Lanczos propagator
//! at `tol = 1e-14` (the time reference), unitarity up to the inner tolerance, bitwise resume from every step, and
//! backward Euler on a diffusive problem.

use lamellar_solvers::c64;
use lamellar_solvers::comm::SerialComm;
use lamellar_solvers::krylov::{DistOperator, HermitianOperator, KrylovOpts};
use lamellar_solvers::linear::{Jacobi, LinearOperator, LinearOpts, OpProps, Shifted};
use lamellar_solvers::outcome::Start;
use lamellar_solvers::scalar::{Scalar, slices_bits_eq};
use lamellar_solvers::time::{
    InnerTol, Integrator, Propagator, Scheme, SemiDiscrete, TimeOpts, UnitaryProblem, compare,
    parse_state,
};
use std::convert::Infallible;

/// The open chain with hopping -1/2 and a harmonic on-site potential: a real symmetric H with ||H|| <= 2 + max V.
struct Chain {
    n: usize,
    v: Vec<f64>,
}

impl Chain {
    fn new(n: usize) -> Self {
        let c = n as f64 / 2.0;
        Self {
            n,
            v: (0..n).map(|i| 0.002 * (i as f64 - c).powi(2)).collect(),
        }
    }
    fn h(&self, x: &[c64], y: &mut [c64]) {
        for i in 0..self.n {
            let l = if i > 0 { x[i - 1] } else { c64::new(0.0, 0.0) };
            let r = if i + 1 < self.n {
                x[i + 1]
            } else {
                c64::new(0.0, 0.0)
            };
            y[i] = x[i].mul_real(1.0 + self.v[i]) - (l + r).mul_real(0.5);
        }
    }
}

impl DistOperator for Chain {
    fn global_len(&self) -> u64 {
        self.n as u64
    }
    fn local_range(&self) -> std::ops::Range<u64> {
        0..self.n as u64
    }
}

impl HermitianOperator for Chain {
    type Error = Infallible;
    fn apply(&mut self, x: &[c64], y: &mut [c64]) -> Result<(), Infallible> {
        self.h(x, y);
        Ok(())
    }
}

impl LinearOperator<c64> for Chain {
    type Error = Infallible;
    fn apply(&mut self, x: &[c64], y: &mut [c64]) -> Result<(), Infallible> {
        self.h(x, y);
        Ok(())
    }
    fn properties(&self) -> OpProps {
        OpProps::GENERAL
            .with_hermitian(true)
            .with_real(true)
            .with_complex_symmetric(true)
    }
    fn diagonal(&self, d: &mut [c64]) -> Option<()> {
        for (i, v) in d.iter_mut().enumerate() {
            *v = c64::new(1.0 + self.v[i], 0.0);
        }
        Some(())
    }
}

/// A Gaussian wave packet with momentum 0.8, unit norm.
fn packet(n: usize) -> Vec<c64> {
    let c = n as f64 * 0.4;
    let mut v: Vec<c64> = (0..n)
        .map(|i| {
            let x = i as f64 - c;
            c64::from_polar((-x * x / 40.0).exp(), 0.8 * x)
        })
        .collect();
    let nn = v.iter().map(|z| z.norm_sqr()).sum::<f64>().sqrt();
    v.iter_mut().for_each(|z| *z /= nn);
    v
}

/// CN error against Lanczos (tol 1e-14) at t = 2 for dt = 0.1, 0.05, 0.025: the observed order is 2 within 10 %
/// (log2 of successive ratios in [1.8, 2.2]); the norm drift is at most steps * 1e-14 (inner rtol 1e-14; the Cayley
/// transform is unitary, so only the inner residual changes the norm), asserted below 1e-12.
#[test]
fn crank_nicolson_is_second_order_and_unitary() {
    let n = 200;
    let psi0 = packet(n);
    let times = [0.0, 1.0, 2.0];
    let mut errs = Vec::new();
    for dt in [0.1, 0.05, 0.025] {
        let cn = TimeOpts::crank_nicolson(dt)
            .with_inner(LinearOpts::new(1e-14, 500))
            .with_monitor_norm(true);
        let lan = KrylovOpts::new(30, 1e-14);
        let (mut a, mut b) = (psi0.clone(), psi0.clone());
        let mut outs = [0usize; 2];
        let cmp = compare(
            &mut Chain::new(n),
            &mut SerialComm,
            &mut a,
            &mut b,
            &times,
            &cn,
            &lan,
            |w, _, _, _| {
                outs[(w == Propagator::Lanczos) as usize] += 1;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(outs, [3, 3]);
        assert!(
            cmp.theta.stats.counts.max_monitor_drift <= 1e-12,
            "{:e}",
            cmp.theta.stats.counts.max_monitor_drift
        );
        assert!(cmp.lanczos.stats.counts.max_norm_drift <= 1e-12);
        assert_eq!(cmp.theta.stats.counts.steps, (2.0 / dt).round() as u64);
        errs.push(cmp.rel_diff);
    }
    for w in errs.windows(2) {
        let order = (w[0] / w[1]).log2();
        assert!(
            (1.8..=2.2).contains(&order),
            "observed order {order} from {errs:?}"
        );
    }
}

/// A run resumed at every step (from the state and counters handed to `ckpt`, through the checkpoint entries)
/// ends bitwise equal to the uninterrupted run, with equal counters.
#[test]
fn resume_from_every_step_is_bitwise() {
    let n = 64;
    let times = [0.0, 0.3, 0.6, 1.2];
    let opts = TimeOpts::crank_nicolson(0.1)
        .with_inner(LinearOpts::new(1e-6, 100))
        .with_inner_rtol(InnerTol::StepScaled { c: 1.0 })
        .with_monitor_norm(true);
    let run = |start: Option<(Vec<c64>, Start<_, _>)>| {
        let mut prob = UnitaryProblem::new(Chain::new(n));
        let mut integ = Integrator::<c64>::new(opts.clone(), n).unwrap();
        let mut m = Jacobi::new(&integ.theta_system(prob.generator())).unwrap();
        let (mut u, st) = match start {
            Some((u, s)) => (u, Some(s)),
            None => (packet(n), None),
        };
        let mut saved = Vec::new();
        let mut outs = Vec::new();
        let o = integ
            .run_resumable(
                &mut prob,
                &mut m,
                &mut SerialComm,
                &mut u,
                &times,
                st,
                |_, _, t, x| {
                    outs.push((t, x.to_vec()));
                    Ok(())
                },
                |_, _, s| {
                    saved.push((s.u.to_vec(), s.stats.counts.to_state(&s.cursor)));
                    Ok(())
                },
            )
            .unwrap();
        (u, o, saved, outs)
    };
    let (u_full, o_full, saved, outs_full) = run(None);
    assert_eq!(o_full.result.step, 12);
    assert_eq!(outs_full.len(), 4);
    for (k, (u, state)) in saved.iter().enumerate() {
        let start = parse_state(state).unwrap();
        assert_eq!(start.cursor.step, k as u64 + 1);
        let (u_res, o_res, _, outs) = run(Some((u.clone(), start)));
        assert!(o_res.resumed);
        assert!(
            slices_bits_eq(&u_res, &u_full),
            "resume after step {}",
            k + 1
        );
        assert!(o_res.stats.counts.bitwise_eq(&o_full.stats.counts));
        // the outputs not yet produced at the cursor are produced, bitwise
        let tail = &outs_full[outs_full.len() - outs.len()..];
        for ((ta, a), (tb, b)) in tail.iter().zip(&outs) {
            assert_eq!(ta, tb);
            assert!(slices_bits_eq(a, b));
        }
    }
}

/// du/dt = -A u with A = tridiag(-1, 2, -1) (real, SPD): backward Euler (first order; the inner method is chosen
/// from the system's properties) and
/// Crank-Nicolson (second order) against the exact eigen-expansion in the sine basis at t = 1.
#[test]
fn diffusive_theta_orders() {
    struct Heat(usize);
    impl DistOperator for Heat {
        fn global_len(&self) -> u64 {
            self.0 as u64
        }
        fn local_range(&self) -> std::ops::Range<u64> {
            0..self.0 as u64
        }
    }
    impl LinearOperator<f64> for Heat {
        type Error = Infallible;
        fn apply(&mut self, x: &[f64], y: &mut [f64]) -> Result<(), Infallible> {
            let n = self.0;
            for i in 0..n {
                let l = if i > 0 { x[i - 1] } else { 0.0 };
                let r = if i + 1 < n { x[i + 1] } else { 0.0 };
                y[i] = 2.0 * x[i] - l - r;
            }
            Ok(())
        }
        fn properties(&self) -> OpProps {
            OpProps::SPD
        }
        fn diagonal(&self, d: &mut [f64]) -> Option<()> {
            d.iter_mut().for_each(|v| *v = 2.0);
            Some(())
        }
    }
    /// du/dt = L u with L = -A.
    struct Prob(Shifted<f64, Heat>);
    impl DistOperator for Prob {
        fn global_len(&self) -> u64 {
            self.0.global_len()
        }
        fn local_range(&self) -> std::ops::Range<u64> {
            self.0.local_range()
        }
    }
    impl SemiDiscrete<f64> for Prob {
        type Error = Infallible;
        fn rhs_explicit(&mut self, _: f64, _: &[f64], f: &mut [f64]) -> Result<(), Infallible> {
            f.fill(0.0);
            Ok(())
        }
        fn explicit_is_zero(&self) -> bool {
            true
        }
        fn implicit(
            &mut self,
            _: f64,
            _: &[f64],
        ) -> Option<&mut dyn LinearOperator<f64, Error = Infallible>> {
            Some(&mut self.0)
        }
    }
    let n = 31;
    let pi = std::f64::consts::PI;
    // u0 = sin(pi k x) + 0.5 sin(3 pi k x) modes 1 and 3 of the discrete sine basis: exact decay exp(-lambda t)
    let lam = |k: f64| 2.0 - 2.0 * (pi * k / (n as f64 + 1.0)).cos();
    let mode = |k: f64, i: usize| (pi * k * (i as f64 + 1.0) / (n as f64 + 1.0)).sin();
    let u0: Vec<f64> = (0..n).map(|i| mode(1.0, i) + 0.5 * mode(3.0, i)).collect();
    let exact: Vec<f64> = (0..n)
        .map(|i| (-lam(1.0)).exp() * mode(1.0, i) + 0.5 * (-lam(3.0)).exp() * mode(3.0, i))
        .collect();
    for (theta, want) in [(1.0, 1.0), (0.5, 2.0)] {
        let mut errs = Vec::new();
        for dt in [0.05, 0.025, 0.0125] {
            let opts =
                TimeOpts::new(Scheme::Theta { theta }, dt).with_inner(LinearOpts::new(1e-14, 200));
            let mut p = Prob(Shifted::new(Heat(n), -1.0, 0.0));
            let mut integ = Integrator::<f64>::new(opts, n).unwrap();
            let mut m = Jacobi::new(&integ.theta_system(&mut p.0)).unwrap();
            let mut u = u0.clone();
            let o = integ
                .run(
                    &mut p,
                    &mut m,
                    &mut SerialComm,
                    &mut u,
                    &[1.0],
                    |_, _, _, _| Ok(()),
                )
                .unwrap();
            assert!(o.stats.counts.inner_iters > 0);
            errs.push(
                u.iter()
                    .zip(&exact)
                    .map(|(a, b)| (a - b).powi(2))
                    .sum::<f64>()
                    .sqrt(),
            );
        }
        for w in errs.windows(2) {
            let order = (w[0] / w[1]).log2();
            assert!(
                (want - 0.2..=want + 0.2).contains(&order),
                "theta {theta}: order {order} from {errs:?}"
            );
        }
    }
}

/// Output times that are not multiples of dt are refused on entry.
#[test]
fn output_times_must_be_multiples_of_dt() {
    let mut prob = UnitaryProblem::new(Chain::new(8));
    let mut integ = Integrator::<c64>::new(TimeOpts::crank_nicolson(0.1), 8).unwrap();
    let mut m = Jacobi::new(&integ.theta_system(prob.generator())).unwrap();
    let mut u = packet(8);
    let r = integ.run(
        &mut prob,
        &mut m,
        &mut SerialComm,
        &mut u,
        &[0.15],
        |_, _, _, _| Ok(()),
    );
    assert!(matches!(
        r,
        Err(lamellar_solvers::SolverError::InvalidInput(_))
    ));
    let _ = c64::zero();
}

/// `TimeOpts::output_times` gives exact multiples of dt that `run` accepts, and refuses a spacing that is not one.
#[test]
fn output_times_helper() {
    let opts = TimeOpts::crank_nicolson(0.1);
    let t = opts.output_times(1.2, 4).unwrap();
    assert_eq!(t.len(), 5);
    assert_eq!(t[0], 0.0);
    for (k, &tk) in t.iter().enumerate() {
        assert_eq!(tk, 3.0 * k as f64 * 0.1);
    }
    assert!(opts.output_times(1.25, 4).is_err());
    assert!(opts.output_times(0.0, 4).is_err());
    let mut prob = UnitaryProblem::new(Chain::new(8));
    let mut integ = Integrator::<c64>::new(opts, 8).unwrap();
    let mut m = Jacobi::new(&integ.theta_system(prob.generator())).unwrap();
    let mut u = packet(8);
    let o = integ
        .run(
            &mut prob,
            &mut m,
            &mut SerialComm,
            &mut u,
            &t,
            |_, _, _, _| Ok(()),
        )
        .unwrap();
    assert_eq!(o.result.step, 12);
}
