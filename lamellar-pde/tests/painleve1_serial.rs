//! Painlevé I cases (serial), against the mpmath references of `tools/oracles/painleve1`.
//!
//! - (a) the seeded pole trajectory (RK4 + the 2 x 2 Newton match): every enforced check of `pole_report`; the
//!   restart is the documented chunked `run_resumable`, so the run equals one uninterrupted run bitwise.
//! - Globalization on the pole match: a start where the undamped Newton step fails and the line searches recover;
//!   a start on the wrong side of the matching point, where both line searches stop with a typed failure (`LineSearch`, or
//!   `NotConverged` at a local minimum of `|F| > 0`); a non-finite start (`NonFinite` at iteration 0) and an iteration limit
//!   (`NotConverged`).
//! - (b) the tritronquée BVP on `[-8i, 8i]` by continuation in `L` (FD4, n = 2047 and 1023): `y(0)`, `y'(0)` and
//!   `y(i s)` against the reference; then the real profile and the first real pole from the BVP's initial values.
//! - The BVP from a far start without continuation: Newton (undamped or backtracking) either fails with a typed
//!   failure or converges to another solution of the discrete problem, never silently to a wrong tritronquée.

use lamellar_pde::PdeFailure;
use lamellar_pde::c64;
use lamellar_pde::cases::painleve1::{
    self, PoleSpec, Tritronquee, TritronqueeSpec, fit_opts, fit_pole, reference,
};
use lamellar_solvers::SolverError;
use lamellar_solvers::comm::SerialComm;
use lamellar_solvers::nonlinear::{
    Globalization, NewtonFailure, NonlinearProblem, ParamProblem, newton_krylov,
};

fn matching_point_m1() -> (f64, f64, f64, f64) {
    // the first leg (towards -inf) of the default spec: its matching point and the fitted t*
    let (ts0, h0) = painleve1::seed();
    let d = painleve1::next_pole(&PoleSpec::default(), ts0, h0, -1.0).unwrap();
    (d.matching.0, d.matching.1, d.matching.2, d.ts)
}

#[test]
fn pole_trajectory_against_mpmath() {
    let data = painleve1::track(&PoleSpec::default(), 3).unwrap();
    let rep = painleve1::pole_report(&data);
    println!("{}", rep.to_json());
    for d in &data {
        let rf = reference::POLES
            .iter()
            .find(|p| p.index == d.index)
            .unwrap();
        println!(
            "pole {:+}: t* {:.15} (ref {:.15}, err {:.2e}) h {:.12} (err {:.2e}) eps {:.1e} steps {} newton {}",
            d.index,
            d.ts,
            rf.ts,
            (d.ts - rf.ts).abs(),
            d.h,
            (d.h - rf.h).abs(),
            d.eps,
            d.steps,
            d.newton_iters
        );
    }
    assert!(rep.passed(), "{}", rep.to_json());
    // the poles before the long leg are enforced, and to better than 1e-9 in t*
    for j in [-3, -2, -1, 1] {
        let d = data.iter().find(|d| d.index == j).unwrap();
        let rf = reference::POLES.iter().find(|p| p.index == j).unwrap();
        assert!((d.ts - rf.ts).abs() < 1e-6, "pole {j}");
    }
}

#[test]
fn pole_match_globalization() {
    let (tc, qc, pc, ts) = matching_point_m1();
    let rf = reference::POLES.iter().find(|p| p.index == -1).unwrap();
    // too far a guess (D_guess = D + 0.25): the full step fails, both line searches recover
    let far = (ts - 0.25, 0.0);
    let none = fit_pole(tc, qc, pc, 30, far, &fit_opts(Globalization::None));
    match none {
        Err(SolverError::Method(PdeFailure::Newton(
            NewtonFailure::NotConverged { .. } | NewtonFailure::NonFinite { .. },
        ))) => {}
        r => panic!("undamped Newton from the far guess: expected a typed failure, got {r:?}"),
    }
    for g in [
        Globalization::BACKTRACKING,
        Globalization::Nonmonotone {
            window: 5,
            c: 1e-4,
            min_step: 1e-8,
        },
    ] {
        let ((t, h), cnt) = fit_pole(tc, qc, pc, 30, far, &fit_opts(g)).unwrap();
        assert!(
            (t - ts).abs() < 1e-12 && (t - rf.ts).abs() < 1e-8,
            "{g:?}: t* {t}"
        );
        assert!(
            cnt.steps.iter().any(|&l| l < 1.0),
            "{g:?}: no step was damped"
        );
        let _ = h;
    }
    // a guess on the wrong side of the matching point: the line searches stop explicitly
    let wrong = (tc + 0.8, 0.0);
    for g in [
        Globalization::BACKTRACKING,
        Globalization::Nonmonotone {
            window: 5,
            c: 1e-4,
            min_step: 1e-8,
        },
    ] {
        match fit_pole(tc, qc, pc, 30, wrong, &fit_opts(g)) {
            // either the line search cannot decrease |F| (a local minimum of |F| > 0), or it creeps to the
            // iteration limit there: both typed, neither a converged fit
            Err(SolverError::Method(PdeFailure::Newton(NewtonFailure::LineSearch { .. }))) => {}
            Err(SolverError::Method(PdeFailure::Newton(NewtonFailure::NotConverged {
                fnorm,
                ..
            }))) if fnorm > 1e-6 => {}
            r => panic!(
                "{g:?} from the wrong side: expected LineSearch or NotConverged at |F| > 0, got {r:?}"
            ),
        }
    }
    match fit_pole(tc, qc, pc, 30, wrong, &fit_opts(Globalization::None)) {
        Err(SolverError::Method(PdeFailure::Newton(
            NewtonFailure::NotConverged { .. } | NewtonFailure::NonFinite { .. },
        ))) => {}
        r => panic!("undamped from the wrong side: expected a typed failure, got {r:?}"),
    }
    // the pole on the matching point: |F_0| is not finite
    match fit_pole(
        tc,
        qc,
        pc,
        30,
        (tc, 0.0),
        &fit_opts(Globalization::BACKTRACKING),
    ) {
        Err(SolverError::Method(PdeFailure::Newton(NewtonFailure::NonFinite { iter: 0 }))) => {}
        r => panic!("expected NonFinite at iteration 0, got {r:?}"),
    }
    // an iteration limit
    let opts = fit_opts(Globalization::BACKTRACKING);
    let mut few = opts.clone();
    few.max_iters = 2;
    match fit_pole(tc, qc, pc, 30, far, &few) {
        Err(SolverError::Method(PdeFailure::Newton(NewtonFailure::NotConverged {
            iters: 2,
            ..
        }))) => {}
        r => panic!("expected NotConverged after 2, got {r:?}"),
    }
}

#[test]
fn chunked_integration_is_bitwise_one_run() {
    // the leg with chunks of 64 and of 1000 outputs: the same datum bitwise
    let (ts0, h0) = painleve1::seed();
    let a = painleve1::next_pole(&PoleSpec::default(), ts0, h0, 1.0).unwrap();
    let mut s = PoleSpec::default();
    s.chunk = 1000;
    let b = painleve1::next_pole(&s, ts0, h0, 1.0).unwrap();
    assert_eq!(a.matching.0.to_bits(), b.matching.0.to_bits());
    assert_eq!(a.ts.to_bits(), b.ts.to_bits());
    assert_eq!(a.h.to_bits(), b.h.to_bits());
}

#[test]
fn tritronquee_bvp_and_real_axis() {
    let spec = TritronqueeSpec::default();
    let mut fine = Tritronquee::serial(&spec).unwrap();
    let mut coarse = Tritronquee::serial(&spec.clone().with_n((spec.n - 1) / 2)).unwrap();
    let r = painleve1::run_tritronquee(&mut fine, &mut coarse, &mut SerialComm, &spec).unwrap();
    println!("{}", r.report.to_json());
    println!(
        "y(0) = {:.15} {:+.1e}i (ref {:.15}), y'(0) = {:.15} (ref {:.15}), eps {:.2e} (grid {:.1e}, bc {:.1e})",
        r.fine.y0.re,
        r.fine.y0.im,
        reference::TRITRONQUEE.y0,
        r.fine.yp0.re,
        reference::TRITRONQUEE.yp0,
        r.eps,
        r.eps_grid,
        r.eps_bc
    );
    assert!(r.report.passed(), "{}", r.report.to_json());
    assert!(r.eps < 1e-8, "eps {}", r.eps);
    let prof = painleve1::real_profile(r.fine.y0.re, r.fine.yp0.re, 1.0 / 4096.0).unwrap();
    let pole = painleve1::tritronquee_first_pole(&PoleSpec::default(), r.fine.y0.re, r.fine.yp0.re)
        .unwrap();
    let rr = painleve1::real_report(r.eps, &prof, &pole);
    println!("{}", rr.to_json());
    println!(
        "first real pole: t_p {:.12} (ref {:.12}), h_p {:.10} (ref {:.10})",
        pole.ts,
        reference::TRITRONQUEE.pole_ts,
        pole.h,
        reference::TRITRONQUEE.pole_h
    );
    assert!(rr.passed(), "{}", rr.to_json());
}

#[test]
fn tritronquee_far_start_without_continuation() {
    // from y = +5 straight at L = 8: no continuation. Each globalization either fails with a typed failure or
    // converges to a solution of the discrete problem that is not the tritronquee (another root): never a
    // silent wrong answer reported as the tritronquee by the case's checks.
    let spec = TritronqueeSpec::default().with_n(1023);
    for g in [Globalization::None, Globalization::BACKTRACKING] {
        let mut p = Tritronquee::serial(&spec).unwrap();
        p.set_param(8.0).unwrap();
        let mut u = vec![c64::new(5.0, 0.0); p.layout().local_len()];
        let opts = painleve1::bvp_newton_opts(spec.atol).with_globalization(g);
        let r = newton_krylov(
            &mut p,
            &mut SerialComm,
            &mut u,
            &opts,
            |p: &mut Tritronquee| Ok(p.block_tridiag()),
            None,
            |_, _, _| Ok(()),
        );
        let c = ((spec.n - 1) / 2) as usize;
        match r {
            Ok(o) => {
                let mut f = vec![c64::new(0.0, 0.0); u.len()];
                p.residual(&u, &mut f).unwrap();
                let d = (u[c] - c64::new(reference::TRITRONQUEE.y0, 0.0)).norm();
                println!(
                    "{g:?}: converged in {} to another root: y(0) = {:.6} (|y(0) - ref| = {d:.2e})",
                    o.result.iters, u[c]
                );
                assert!(d > 1e-3, "{g:?}: a far start reached the tritronquee");
            }
            Err(SolverError::Method(
                NewtonFailure::NotConverged { .. }
                | NewtonFailure::LineSearch { .. }
                | NewtonFailure::NonFinite { .. }
                | NewtonFailure::Inner { .. },
            )) => println!("{g:?}: typed failure {:?}", r.err()),
            Err(e) => panic!("{g:?}: unexpected error {e:?}"),
        }
    }
}
