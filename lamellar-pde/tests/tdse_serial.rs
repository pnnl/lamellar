//! Case 1 serially in 1D: the coherent-state error of the Lanczos propagator below the a-priori spatial bound,
//! the spatial order under refinement (FD2 and FD4), the norm drift, and CN's second order against the tol-1e-13
//! Lanczos time reference on one grid.

use lamellar_pde::c64;
use lamellar_pde::cases::tdse_harmonic::{Spec, fill_exact, spatial_bound};
use lamellar_pde::disc::Schrodinger;
use lamellar_pde::grid::GridLayout;
use lamellar_pde::report::{observed_orders, rel_diff};
use lamellar_pde::stencil::FdOrder;
use lamellar_solvers::comm::SerialComm;
use lamellar_solvers::krylov::{self, KrylovOpts};
use lamellar_solvers::linear::LinearOpts;
use lamellar_solvers::time::{Monitor, TimeOpts, compare};

fn spec(n: u64, order: FdOrder) -> Spec<1> {
    // omega L^2 = 400 (box rule: omega (L - 2a)^2 = 289 >= 75)
    Spec::new(n, 20.0, 1.0, [1.5], order)
}

fn lanczos_error(sp: &Spec<1>) -> (f64, f64, f64) {
    sp.validate().unwrap();
    let g = sp.grid().unwrap();
    let mut h = Schrodinger::serial(g.clone(), sp.order, sp.potential()).unwrap();
    let lay = GridLayout::serial(&g).unwrap();
    let n = sp.n as usize;
    let mut psi = vec![c64::new(0.0, 0.0); n];
    fill_exact(&lay, sp, 0.0, &mut psi).unwrap();
    let times = sp.times();
    let out = krylov::evolve(
        &mut h,
        &mut SerialComm,
        &mut psi,
        &times,
        &KrylovOpts::new(sp.m, sp.tol),
        |_, _, _, _| Ok(()),
    )
    .unwrap();
    let mut ex = vec![c64::new(0.0, 0.0); n];
    fill_exact(&lay, sp, sp.t_end, &mut ex).unwrap();
    let err = rel_diff(&mut SerialComm, &psi, &ex).unwrap();
    let bound = spatial_bound(&mut h, &mut SerialComm, &lay, sp, sp.t_end, 17).unwrap();
    (err, bound, out.stats.counts.max_norm_drift)
}

/// Error <= the a-priori bound t max|τ| (plus steps * tol for the time error); observed order within 0.25 of 2
/// (FD2) and 4 (FD4) over n = 128, 256, 512 (h = 0.156 .. 0.039); norm drift <= 1e-12 (Lanczos tol 1e-13 per step,
/// about 10 steps).
#[test]
fn coherent_state_error_bound_and_order() {
    for (order, want) in [(FdOrder::Fd2, 2.0), (FdOrder::Fd4, 4.0)] {
        let mut errs = Vec::new();
        for n in [128u64, 256, 512] {
            let (err, bound, drift) = lanczos_error(&spec(n, order));
            assert!(
                err <= bound + 1e-11,
                "{order:?} n={n}: error {err:e} > bound {bound:e}"
            );
            assert!(drift <= 1e-12, "{order:?} n={n}: norm drift {drift:e}");
            errs.push(err);
        }
        for o in observed_orders(&errs, 2.0) {
            assert!((o - want).abs() < 0.25, "{order:?}: orders from {errs:?}");
        }
    }
}

/// CN vs the tol-1e-13 Lanczos reference on one grid: order 2 in dt within 0.1 (dt = T/100, T/200, T/400); CN norm
/// drift <= 1e-12 (inner rtol 1e-14 per step: the Cayley transform is unitary up to the inner residual, at most a
/// few hundred steps).
#[test]
fn crank_nicolson_against_lanczos() {
    let sp = spec(256, FdOrder::Fd2);
    let g = sp.grid().unwrap();
    let lay = GridLayout::serial(&g).unwrap();
    let mut errs = Vec::new();
    for k in [100.0, 200.0, 400.0] {
        let dt = sp.t_end / k;
        let s = sp.clone().with_times(sp.t_end, 1).with_dt(dt);
        let mut h = Schrodinger::serial(g.clone(), s.order, s.potential()).unwrap();
        let mut a = vec![c64::new(0.0, 0.0); 256];
        fill_exact(&lay, &s, 0.0, &mut a).unwrap();
        let mut b = a.clone();
        let cn = TimeOpts::crank_nicolson(dt)
            .with_inner(LinearOpts::new(1e-14, 200))
            .with_monitor_norm(true);
        let cmp = compare(
            &mut h,
            &mut SerialComm,
            &mut a,
            &mut b,
            &s.times(),
            &cn,
            &KrylovOpts::new(30, 1e-13),
            |_, _, _, _| Ok(()),
        )
        .unwrap();
        assert!(cmp.theta.stats.counts.max_monitor_drift <= 1e-12);
        assert_eq!(cmp.theta.stats.counts.monitor, Some(Monitor::Norm));
        errs.push(cmp.rel_diff);
    }
    for o in observed_orders(&errs, 2.0) {
        assert!((o - 2.0).abs() < 0.1, "CN orders from {errs:?}");
    }
}

/// The box-rule helper: the coherent-state edge amplitude, the rule's boundary, squeezing, and the serial
/// constructor's refusal of a non-finite potential.
#[test]
fn edge_amplitude_and_potential_checks() {
    use lamellar_pde::cases::tdse_harmonic::{BOX_RULE_EDGE, edge_amplitude};
    // omega = 1, L = 12, a = 1: exp(-(6 - 1)^2 / 2)
    assert!((edge_amplitude(1.0, 12.0, 1.0, 1.0) / (-12.5f64).exp() - 1.0).abs() < 1e-14);
    // on the rule's boundary omega (L - 2a)^2 = 75 the amplitude is exp(-75/8)
    let l = 75f64.sqrt() + 2.0;
    assert!((edge_amplitude(1.0, l, 1.0, 1.0) / BOX_RULE_EDGE - 1.0).abs() < 1e-12);
    // squeezing by s or 1/s widens the state the same way
    assert_eq!(
        edge_amplitude(1.0, 12.0, 1.0, 2.0),
        edge_amplitude(1.0, 12.0, 1.0, 0.5)
    );
    assert!(edge_amplitude(1.0, 12.0, 1.0, 2.0) > edge_amplitude(1.0, 12.0, 1.0, 1.0));
    assert_eq!(edge_amplitude(1.0, 2.0, 1.0, 1.0), 1.0);
    let sp = Spec::<3>::new(16, 12.0, 1.0, [1.0, 0.0, 0.0], FdOrder::Fd2);
    let g = sp.grid().unwrap();
    let bad = |x: [f64; 3]| if x[0] > 5.0 { f64::NAN } else { 0.0 };
    assert!(Schrodinger::serial(g, FdOrder::Fd2, bad).is_err());
}

/// The free reference functions: `gaussian_state` with zero momentum is `coherent_state` at `t = 0` (to rounding),
/// and both are normalized: on 1D `[-10, 10)` with h = 0.05 the rectangle rule is spectrally accurate for these
/// Gaussians (the tails beyond the box are below 1e-21), so `sum |u|^2 h = 1` to 1e-12.
#[test]
fn free_coherent_and_gaussian_states() {
    use lamellar_pde::cases::tdse_harmonic::{coherent_state, gaussian_state};
    let (w, a) = (1.3, [1.5]);
    let h = 0.05;
    let xs: Vec<f64> = (0..400).map(|i| -10.0 + i as f64 * h).collect();
    for &x in &xs {
        let c = coherent_state(w, a, [x], 0.0);
        let g = gaussian_state(w, a, [0.0], [x]);
        assert!(
            (c - g).norm() <= 1e-15 * c.norm().max(1e-300),
            "{x}: {c} vs {g}"
        );
    }
    for t in [0.0, 0.4, 2.0] {
        let m: f64 = xs
            .iter()
            .map(|&x| coherent_state(w, a, [x], t).norm_sqr() * h)
            .sum();
        assert!((m - 1.0).abs() <= 1e-12, "t {t}: mass {m}");
    }
    let m: f64 = xs
        .iter()
        .map(|&x| gaussian_state(w, [0.5], [2.0], [x]).norm_sqr() * h)
        .sum();
    assert!((m - 1.0).abs() <= 1e-12, "moving packet: mass {m}");
}
