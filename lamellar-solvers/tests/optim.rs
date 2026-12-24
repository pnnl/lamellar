//! `optim`: Riemannian L-BFGS on products of Stiefel manifolds, against synthetic objectives with known optima, over
//! serial and simulated PEs (threads with the `TeamComm` contract, including `Comm::split`).

mod sim;
mod synth;

use lamellar_solvers::SolverError;
use lamellar_solvers::c64;
use lamellar_solvers::checkpoint::{CheckpointConfig, Slots};
use lamellar_solvers::comm::{Comm, CommError, SerialComm};
use lamellar_solvers::optim::{
    Backtrack, Factor, HistoryPrecision, LbfgsCheckpoint, LbfgsFailure, LbfgsOpts, LbfgsResult,
    LbfgsStats, LineSearch, PairTransport, ProductVec, Retraction, StiefelProduct, Stop,
    ValueNoise, minimize, minimize_resumable, parse_state,
};
use lamellar_solvers::scalar::Scalar;
use lamellar_solvers::{Outcome, Start};
use sim::sim;
use synth::*;

type Res = Result<Outcome<LbfgsResult, LbfgsStats>, SolverError<CommError, LbfgsFailure>>;

fn serial_run<S: Scalar>(
    factors: Vec<Factor>,
    obj: &mut Synth<S>,
    opts: &LbfgsOpts,
    seed: u64,
) -> (Res, ProductVec<S>, StiefelProduct<S>) {
    let m = StiefelProduct::<S>::serial(factors).unwrap();
    let mut c = SerialComm;
    let mut x = m.random_point(&mut c, seed).unwrap();
    let r = minimize(&mut c, &m, obj, &mut x, opts);
    (r, x, m)
}

fn defect<S: Scalar>(m: &StiefelProduct<S>, x: &ProductVec<S>) -> f64 {
    m.ortho_defect(&mut SerialComm, x).unwrap()
}

fn small_factors() -> Vec<Factor> {
    vec![
        Factor::new(60, 4),
        Factor::new(30, 2).with_weight(2.5),
        Factor::new(12, 12),
        Factor::new(40, 1).with_weight(0.5),
    ]
}

fn brockett_obj<S: Scalar>(fs: &[Factor], seed: u64) -> Synth<S> {
    Synth::new(
        fs.iter()
            .enumerate()
            .map(|(i, f)| brockett::<S>(f, 1.0 + i as f64, seed + i as u64))
            .collect(),
    )
}

fn check_optimum<S: Scalar>(
    fs: Vec<Factor>,
    obj: &mut Synth<S>,
    opts: &LbfgsOpts,
    tol: f64,
) -> (LbfgsResult, LbfgsStats) {
    let fstar = obj.optimum(&fs).unwrap();
    let (r, x, m) = serial_run(fs, obj, opts, 7);
    let out = r.unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(out.result.stop, Stop::Gradient, "{:?}", out.result);
    assert!(out.result.grad_norm <= opts.gtol);
    let err = (out.result.f - fstar).abs() / fstar.abs().max(1.0);
    assert!(
        err <= tol,
        "f = {} f* = {fstar} rel err {err:e}",
        out.result.f
    );
    assert!(defect(&m, &x) <= 1e-12, "defect {}", defect(&m, &x));
    assert!(out.result.ortho_defect <= 1e-12);
    (out.result, out.stats)
}

// ------------------------------------------------------------------------------------------------ convergence

#[test]
fn brockett_f64_and_c64_reach_the_optimum() {
    for ls in [LineSearch::ARMIJO, LineSearch::WOLFE] {
        for rt in [Retraction::Polar, Retraction::Qr] {
            let opts = LbfgsOpts::new(1e-9, 2000)
                .with_line_search(ls)
                .with_retraction(rt);
            let fs = small_factors();
            check_optimum::<f64>(fs.clone(), &mut brockett_obj(&fs, 3), &opts, 1e-12);
            check_optimum::<c64>(fs.clone(), &mut brockett_obj(&fs, 3), &opts, 1e-12);
        }
    }
}

#[test]
fn procrustes_reaches_the_polar_factor() {
    // q >= p (a full-rank B C^H: an isolated minimiser) and p < n (O(n) has two components)
    let fs = vec![
        Factor::new(50, 3),
        Factor::new(20, 5).with_weight(3.0),
        Factor::new(7, 6),
    ];
    let terms = |s| -> Vec<Term<_>> {
        fs.iter()
            .enumerate()
            .map(|(i, f)| procrustes(f, f.cols.max(4), 1.0, s + i as u64))
            .collect()
    };
    let opts = LbfgsOpts::new(1e-9, 2000);
    let (r, _) = check_optimum::<f64>(fs.clone(), &mut Synth::new(terms(11)), &opts, 1e-12);
    assert!(r.iterations > 3);
    let tc = |s| -> Vec<Term<c64>> {
        fs.iter()
            .enumerate()
            .map(|(i, f)| procrustes(f, f.cols.max(4), 1.0, s + i as u64))
            .collect()
    };
    check_optimum::<c64>(
        fs.clone(),
        &mut Synth::new(tc(11)),
        &opts.clone().with_line_search(LineSearch::WOLFE),
        1e-12,
    );
}

#[test]
fn variants_converge() {
    let fs = vec![Factor::new(40, 3), Factor::new(25, 2).with_weight(2.0)];
    let lss = [
        LineSearch::ARMIJO,
        LineSearch::Armijo {
            c1: 1e-4,
            backtrack: Backtrack::Interpolate,
            max_trials: 60,
        },
        LineSearch::WOLFE,
    ];
    for ls in lss {
        for rt in [Retraction::Polar, Retraction::Qr] {
            for pt in [PairTransport::Projected, PairTransport::Embedded] {
                for h in [HistoryPrecision::F64, HistoryPrecision::F32] {
                    for nm in [1, 5] {
                        let opts = LbfgsOpts::new(1e-9, 3000)
                            .with_line_search(ls)
                            .with_retraction(rt)
                            .with_pairs(pt)
                            .with_history(h)
                            .with_nonmonotone(nm)
                            .with_memory(5);
                        let (r, st) = check_optimum::<f64>(
                            fs.clone(),
                            &mut brockett_obj(&fs, 5),
                            &opts,
                            1e-11,
                        );
                        let peak = st.counts.peak_vectors;
                        // f32 history: x, g, d, the trial point and the transient f64 s and y
                        let bound = if h == HistoryPrecision::F64 {
                            4 + 2 * 5
                        } else {
                            6
                        };
                        assert!(peak <= bound, "{ls:?} {rt:?} {pt:?} {h:?}: peak {peak}");
                        if h == HistoryPrecision::F32 {
                            assert!(st.counts.peak_f32_vectors <= 10);
                        }
                        assert!(r.iterations < 3000);
                    }
                }
            }
        }
    }
}

#[test]
fn polar_and_qr_reach_the_same_point() {
    let fs = small_factors();
    let opts = LbfgsOpts::new(1e-10, 3000);
    let mut pts = Vec::new();
    for rt in [Retraction::Polar, Retraction::Qr] {
        let (r, x, _) = serial_run::<c64>(
            fs.clone(),
            &mut brockett_obj(&fs, 9),
            &opts.clone().with_retraction(rt),
            4,
        );
        let _ = r.unwrap();
        pts.push(x);
    }
    // the Brockett minimiser is unique up to a phase per column: compare moduli
    for (a, b) in pts[0].slices().zip(pts[1].slices()) {
        for (u, v) in a.iter().zip(b) {
            assert!((u.abs() - v.abs()).abs() < 1e-7, "{u} vs {v}");
        }
    }
}

#[test]
fn coupled_product_converges_with_both_retractions() {
    let fs = vec![
        Factor::new(30, 3),
        Factor::new(45, 3).with_weight(2.0),
        Factor::new(20, 2),
    ];
    let mk = || {
        let mut o: Synth<c64> = brockett_obj(&fs, 2);
        o.coupling = Some(coupling(&fs, &[0, 1], 8));
        o
    };
    let mut fv = Vec::new();
    for rt in [Retraction::Polar, Retraction::Qr] {
        let (r, x, m) = serial_run(
            fs.clone(),
            &mut mk(),
            &LbfgsOpts::new(1e-9, 3000).with_retraction(rt),
            4,
        );
        let out = r.unwrap();
        assert_eq!(out.result.stop, Stop::Gradient);
        assert!(defect(&m, &x) < 1e-12);
        fv.push(out.result.f);
    }
    assert!(
        (fv[0] - fv[1]).abs() <= 1e-9 * fv[0].abs().max(1.0),
        "{fv:?}"
    );
}

// ------------------------------------------------------------------------------------------------ failures (T1a)

fn assert_on_manifold<S: Scalar>(m: &StiefelProduct<S>, x: &ProductVec<S>) {
    let d = defect(m, x);
    assert!(d <= 1e-10, "x left the manifold: defect {d:e}");
}

#[test]
fn every_failure_leaves_x_on_the_manifold() {
    let fs = small_factors();
    // NotConverged
    let (r, x, m) = serial_run::<f64>(
        fs.clone(),
        &mut brockett_obj(&fs, 3),
        &LbfgsOpts::new(1e-12, 3),
        1,
    );
    match r {
        Err(SolverError::Method(LbfgsFailure::NotConverged { iters: 3, .. })) => {}
        other => panic!("{:?}", other.map(|o| o.result)),
    }
    assert_on_manifold(&m, &x);
    // NonFinite (a NaN after a few gradients), both line searches
    for ls in [LineSearch::ARMIJO, LineSearch::WOLFE] {
        let mut o = brockett_obj::<f64>(&fs, 3);
        o.nan_after = Some(6);
        let (r, x, m) = serial_run(
            fs.clone(),
            &mut o,
            &LbfgsOpts::new(1e-12, 100).with_line_search(ls),
            1,
        );
        assert!(
            matches!(r, Err(SolverError::Method(LbfgsFailure::NonFinite { .. }))),
            "{:?}",
            r.map(|o| o.result)
        );
        assert!(x.slices().all(|s| s.iter().all(|v| v.is_finite())));
        assert_on_manifold(&m, &x);
    }
    // OffManifold: re-orthonormalise every iteration with an impossible tolerance
    let opts = LbfgsOpts::new(1e-12, 100)
        .with_reorth_every(1)
        .with_drift_tol(1e-300);
    let (r, x, m) = serial_run::<c64>(fs.clone(), &mut brockett_obj(&fs, 3), &opts, 1);
    assert!(
        matches!(
            r,
            Err(SolverError::Method(LbfgsFailure::OffManifold { .. }))
        ),
        "{:?}",
        r.map(|o| o.result)
    );
    assert_on_manifold(&m, &x);
    // LineSearch: an inverted gradient with three Armijo trials, above the noise floor
    let mut o = brockett_obj::<f64>(&fs, 3);
    o.flip = true;
    let ls = LineSearch::Armijo {
        c1: 1e-4,
        backtrack: Backtrack::Halve,
        max_trials: 3,
    };
    let m = StiefelProduct::<f64>::serial(fs.clone()).unwrap();
    let x0 = m.random_point(&mut SerialComm, 1).unwrap();
    let mut x = x0.clone();
    let r = minimize(
        &mut SerialComm,
        &m,
        &mut o,
        &mut x,
        &LbfgsOpts::new(1e-12, 100).with_line_search(ls),
    );
    assert!(
        matches!(
            r,
            Err(SolverError::Method(LbfgsFailure::LineSearch {
                iter: 0,
                trials: 3
            }))
        ),
        "{:?}",
        r.map(|o| (o.result, o.stats.counts))
    );
    assert!(x.bits_eq(&x0), "a failed search must leave x unchanged");
    // an off-manifold start
    let mut xs = x0.clone();
    xs.slices_mut()
        .for_each(|s| s.iter_mut().for_each(|v| *v *= 1.001));
    let r = minimize(
        &mut SerialComm,
        &m,
        &mut brockett_obj(&fs, 3),
        &mut xs,
        &LbfgsOpts::new(1e-9, 100),
    );
    assert!(matches!(r, Err(SolverError::InvalidInput(_))));
    // a gtol far below the rounding floor
    let mut x = x0.clone();
    let r = minimize(
        &mut SerialComm,
        &m,
        &mut brockett_obj(&fs, 3),
        &mut x,
        &LbfgsOpts::new(1e-30, 100),
    );
    assert!(
        matches!(r, Err(SolverError::InvalidOpts(_))),
        "{:?}",
        r.map(|o| o.result)
    );
    assert!(x.bits_eq(&x0));
    // bad options
    for bad in [
        LbfgsOpts::new(1e-9, 10).with_memory(0),
        LbfgsOpts::new(-1.0, 10),
        LbfgsOpts::new(1e-9, 10).with_first_step(0.0),
    ] {
        let mut x = x0.clone();
        let r = minimize(&mut SerialComm, &m, &mut brockett_obj(&fs, 3), &mut x, &bad);
        assert!(matches!(r, Err(SolverError::InvalidOpts(_))));
    }
}

#[test]
fn noise_floor_is_a_stop_not_a_failure() {
    let fs = vec![Factor::new(60, 3), Factor::new(30, 2)];
    let mut o = brockett_obj::<f64>(&fs, 3);
    o.value_noise = 1e-6;
    o.grad_noise = 1e-5;
    o.declared_noise = Some(1e-5);
    let opts = LbfgsOpts::new(1e-12, 5000).with_line_search(LineSearch::Wolfe {
        c1: 1e-4,
        c2: 0.9,
        max_trials: 4,
    });
    let (r, x, m) = serial_run(fs.clone(), &mut o, &opts, 2);
    let out = r.unwrap_or_else(|e| panic!("{e}"));
    match out.result.stop {
        Stop::NoiseFloor { noise, .. } => assert_eq!(noise, 1e-5),
        s => panic!("{s:?}"),
    }
    assert!(out.result.grad_norm > opts.gtol);
    assert!(out.stats.counts.noise_mode_iters > 0);
    assert!(out.stats.counts.peak_vectors <= 4 + 2 * opts.memory as u64);
    assert_on_manifold(&m, &x);
}

#[test]
fn gradient_floor_follows_a_growing_gradient() {
    // ||G|| grows about 100x from a random start to the optimum: the floor is recomputed every iteration (N4)
    let n = 10000;
    let f = Factor::new(n as u64, 1);
    let mut a = vec![0.0; n];
    for (r, v) in a.iter_mut().enumerate() {
        *v = 0.5 + rnd(1, r as u64);
    }
    a[17] = -1e4;
    let mut o = Synth::<f64>::new(vec![Term::Brockett {
        c: 1.0,
        a,
        nw: vec![1.0],
    }]);
    let opts = LbfgsOpts::new(1e-11, 5000);
    let (r, _, _) = serial_run(vec![f], &mut o, &opts, 3);
    let out = r.unwrap_or_else(|e| panic!("{e}"));
    match out.result.stop {
        Stop::GradientFloor { grad_norm, floor } => {
            assert!(grad_norm > opts.gtol && grad_norm <= 10.0 * floor);
            assert_eq!(floor, out.result.grad_floor);
            assert!(floor > opts.gtol / 10.0);
        }
        s => panic!("{s:?} {:?}", out.result),
    }
    assert!((out.result.f + 1e4).abs() < 1e-8);
}

// ------------------------------------------------------------------------------------------------ N3, N6, M2, T2

#[test]
fn orbit_weights_reproduce_the_full_iteration() {
    // full space: 3 copies of A = St(20, 3) and 6 copies of B = St(15, 2), with a permutation-symmetric objective;
    // reduced: A with weight 3, B with weight 6 (and the coupling's D scaled by 3); from a symmetric start the
    // iterations agree (to rounding)
    let fa = Factor::new(20, 3);
    let fb = Factor::new(15, 2);
    let ta = brockett::<f64>(&fa, 1.0, 21);
    let tb = brockett::<f64>(&fb, 1.0, 22);
    let scale = |t: &Term<f64>, s: f64| match t {
        Term::Brockett { c, a, nw } => Term::Brockett {
            c: c * s,
            a: a.clone(),
            nw: nw.clone(),
        },
        _ => unreachable!(),
    };
    let mut full_f = vec![fa.clone(); 3];
    full_f.extend(vec![fb.clone(); 6]);
    let mut full = Synth::new(
        (0..9)
            .map(|i| if i < 3 { ta.clone() } else { tb.clone() })
            .collect(),
    );
    let cp = coupling::<f64>(std::slice::from_ref(&fa), &[0], 5);
    full.coupling = Some(synth::Coupling {
        factors: vec![0, 1, 2],
        d: vec![cp.d[0].clone(); 3],
        t: cp.t.clone(),
        p: 3,
    });
    let red_f = vec![fa.clone().with_weight(3.0), fb.clone().with_weight(6.0)];
    let mut red = Synth::new(vec![scale(&ta, 3.0), scale(&tb, 6.0)]);
    red.coupling = Some(synth::Coupling {
        factors: vec![0],
        d: vec![cp.d[0].iter().map(|v| 3.0 * v).collect()],
        t: cp.t.clone(),
        p: 3,
    });
    for rt in [Retraction::Polar, Retraction::Qr] {
        let opts = LbfgsOpts::new(1e-9, 500).with_retraction(rt);
        let mr = StiefelProduct::<f64>::serial(red_f.clone()).unwrap();
        let mut xr = mr.random_point(&mut SerialComm, 3).unwrap();
        let mf = StiefelProduct::<f64>::serial(full_f.clone()).unwrap();
        let pr: Vec<Vec<f64>> = xr.slices().map(|s| s.to_vec()).collect();
        let pf: Vec<Vec<f64>> = (0..9)
            .map(|i| if i < 3 { pr[0].clone() } else { pr[1].clone() })
            .collect();
        let mut xf = scatter(&mf, &pf);
        let or = minimize(&mut SerialComm, &mr, &mut red.clone(), &mut xr, &opts).unwrap();
        let of = minimize(&mut SerialComm, &mf, &mut full.clone(), &mut xf, &opts).unwrap();
        let (cr, cf) = (&or.stats.counts, &of.stats.counts);
        let k = cr.f.len().min(cf.f.len()).min(15);
        for i in 0..k {
            let rel = (cr.f[i] - cf.f[i]).abs() / cf.f[i].abs().max(1.0);
            assert!(
                rel < 1e-9,
                "{rt:?} iteration {i}: f {} vs {}",
                cr.f[i],
                cf.f[i]
            );
            let rg = (cr.grad_norm[i] - cf.grad_norm[i]).abs() / cf.grad_norm[i].max(1e-300);
            assert!(
                rg < 1e-6 || cf.grad_norm[i] < 1e-7,
                "{rt:?} iteration {i}: |g| {} vs {}",
                cr.grad_norm[i],
                cf.grad_norm[i]
            );
        }
        assert!((or.result.f - of.result.f).abs() <= 1e-10 * of.result.f.abs().max(1.0));
    }
}

#[test]
fn wolfe_pairs_refused_by_the_cautious_test() {
    let fs = small_factors();
    let opts = LbfgsOpts::new(1e-9, 5000)
        .with_line_search(LineSearch::WOLFE)
        .with_cautious(0.3)
        .with_memory(4);
    let (r, x, m) = serial_run::<f64>(fs.clone(), &mut brockett_obj(&fs, 3), &opts, 2);
    let out = r.unwrap_or_else(|e| panic!("{e}"));
    assert!(out.stats.counts.pairs_skipped > 0);
    assert!(out.stats.counts.peak_vectors <= 4 + 2 * 4);
    assert_on_manifold(&m, &x);
}

#[test]
fn vector_peak_is_four_plus_two_m_in_every_mode() {
    let fs = small_factors();
    for mem in [1, 3, 8] {
        let modes = [
            LbfgsOpts::new(1e-9, 3000),
            LbfgsOpts::new(1e-9, 3000).with_line_search(LineSearch::WOLFE),
            // noise mode on most iterations
            LbfgsOpts::new(1e-9, 3000).with_value_noise(ValueNoise::Relative(1e-2)),
        ];
        for opts in modes {
            let opts = opts.with_memory(mem);
            let (r, _, _) = serial_run::<c64>(fs.clone(), &mut brockett_obj(&fs, 3), &opts, 2);
            let st = match r {
                Ok(o) => o.stats,
                Err(e) => panic!("{e}"),
            };
            assert!(
                st.counts.peak_vectors <= 4 + 2 * mem as u64,
                "{opts:?}: {}",
                st.counts.peak_vectors
            );
        }
    }
}

#[test]
fn rate_beats_steepest_descent() {
    // the Rayleigh quotient on the sphere: Hessian condition kappa = (l_n - l_1) / (l_2 - l_1) = 100
    let n = 400;
    let kappa: f64 = 100.0;
    let a: Vec<f64> = (0..n)
        .map(|i| {
            if i == 0 {
                0.0
            } else {
                kappa.powf((i - 1) as f64 / (n - 2) as f64)
            }
        })
        .collect();
    let mut o = Synth::<f64>::new(vec![Term::Brockett {
        c: 1.0,
        a,
        nw: vec![1.0],
    }]);
    let (r, _, _) = serial_run(
        vec![Factor::new(n as u64, 1)],
        &mut o,
        &LbfgsOpts::new(1e-10, 2000),
        5,
    );
    let out = r.unwrap();
    let f = &out.stats.counts.f;
    let last = f.iter().rposition(|v| *v > 1e-14).unwrap();
    assert!(last > 12, "too few iterations to measure a rate");
    let rate = (f[last] / f[10]).powf(1.0 / (last - 10) as f64);
    let sd = ((kappa - 1.0) / (kappa + 1.0)).powi(2);
    let cg = ((kappa.sqrt() - 1.0) / (kappa.sqrt() + 1.0)).powi(2);
    println!(
        "value contraction per iteration {rate:.4}; steepest descent {sd:.4}; sqrt(kappa) model {cg:.4} (ratio {:.3})",
        rate.ln() / cg.ln()
    );
    assert!(
        rate < sd,
        "rate {rate} not better than steepest descent {sd}"
    );
}

// ------------------------------------------------------------------------------------------------ determinism

fn big_factors() -> Vec<Factor> {
    // a factor split over three pieces (two SLOT_ROWS chunks + rest), one unsplit, one split over two
    vec![
        Factor::new(40000, 3).with_pieces(3),
        Factor::new(200, 4).with_weight(2.0),
        Factor::new(33000, 2).with_pieces(2),
    ]
}

struct RunOut<S> {
    f: u64,
    counts: lamellar_solvers::optim::LbfgsCounts,
    x: Vec<Vec<S>>,
    stop: String,
}

fn sim_run<S: Scalar>(
    np: usize,
    fs: Vec<Factor>,
    owner: Vec<u32>,
    opts: LbfgsOpts,
    seed: u64,
) -> RunOut<S>
where
    Synth<S>: Send,
{
    let n = fs.iter().map(|f| f.pieces as usize).sum::<usize>();
    let outs = sim(np, move |c| {
        let m = StiefelProduct::<S>::new(c, fs.clone(), owner.clone()).unwrap();
        let mut o = brockett_obj::<S>(&fs, seed);
        let mut x = m.random_point(c, 5).unwrap();
        let r = minimize(c, &m, &mut o, &mut x, &opts);
        let (f, counts, stop) = match r {
            Ok(o) => (
                o.result.f.to_bits(),
                o.stats.counts,
                format!("{:?}", o.result.stop),
            ),
            Err(e) => panic!("{e}"),
        };
        (f, counts, stop, local_pieces(&m, &x))
    });
    for o in &outs[1..] {
        assert_eq!(o.0, outs[0].0);
        assert!(o.1.bitwise_eq(&outs[0].1));
    }
    let (f, counts, stop) = (outs[0].0, outs[0].1.clone(), outs[0].2.clone());
    RunOut {
        f,
        counts,
        stop,
        x: assemble(n, outs.into_iter().map(|o| o.3)),
    }
}

fn assert_same<S: Scalar>(a: &RunOut<S>, b: &RunOut<S>, what: &str) {
    assert_eq!(a.f, b.f, "{what}: f");
    assert_eq!(a.stop, b.stop, "{what}: stop");
    assert!(
        a.counts.bitwise_eq(&b.counts),
        "{what}: counts\n{:?}\n{:?}",
        a.counts,
        b.counts
    );
    assert!(bits_eq(&a.x, &b.x), "{what}: x");
}

#[test]
fn bitwise_across_pe_counts_and_owner_maps() {
    let fs = big_factors();
    let n = 6;
    let cfgs = [
        LbfgsOpts::new(1e-9, 400),
        LbfgsOpts::new(1e-9, 400)
            .with_line_search(LineSearch::WOLFE)
            .with_retraction(Retraction::Qr)
            .with_reorth_every(7),
    ];
    for (ci, opts) in cfgs.into_iter().enumerate() {
        let base = sim_run::<f64>(1, fs.clone(), vec![0; n], opts.clone(), 3);
        assert_eq!(base.stop, "Gradient");
        for np in 2..=7 {
            let owner = random_owner(n, np, 100 + np as u64 + 10 * ci as u64);
            assert_same(
                &base,
                &sim_run::<f64>(np, fs.clone(), owner.clone(), opts.clone(), 3),
                &format!("f64 P={np} {owner:?}"),
            );
        }
        // a split factor on non-adjacent PEs, PEs that own nothing
        assert_same(
            &base,
            &sim_run::<f64>(7, fs.clone(), vec![6, 1, 4, 2, 0, 6], opts.clone(), 3),
            "f64 scattered",
        );
        assert_same(
            &base,
            &sim_run::<f64>(7, fs.clone(), vec![5, 5, 5, 5, 3, 3], opts.clone(), 3),
            "f64 idle PEs",
        );
    }
    let opts = LbfgsOpts::new(1e-9, 400)
        .with_history(HistoryPrecision::F32)
        .with_pairs(PairTransport::Embedded);
    let base = sim_run::<c64>(1, fs.clone(), vec![0; n], opts.clone(), 4);
    for np in [3, 5, 7] {
        let owner = random_owner(n, np, 7 * np as u64);
        assert_same(
            &base,
            &sim_run::<c64>(np, fs.clone(), owner, opts.clone(), 4),
            &format!("c64 P={np}"),
        );
    }
}

#[cfg(feature = "rayon")]
#[test]
fn bitwise_across_threads_and_par() {
    let fs = big_factors();
    let run = |par: bool, threads: usize, s: u64| {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .unwrap();
        let fs = fs.clone();
        pool.install(move || {
            let opts = LbfgsOpts::new(1e-9, 300)
                .with_par(par)
                .with_line_search(LineSearch::WOLFE);
            let (r, x, m) = serial_run::<c64>(fs.clone(), &mut brockett_obj(&fs, s), &opts, 2);
            let o = r.unwrap();
            (o.result.f.to_bits(), o.stats.counts, local_pieces(&m, &x))
        })
    };
    let base = run(false, 1, 1);
    for (par, th) in [(true, 1), (true, 2), (true, 4), (true, 8), (false, 8)] {
        let o = run(par, th, 1);
        assert_eq!(o.0, base.0, "par {par} threads {th}");
        assert!(o.1.bitwise_eq(&base.1));
        assert!(
            o.2.iter()
                .zip(&base.2)
                .all(|(a, b)| a.0 == b.0 && a.1.iter().zip(&b.1).all(|(u, v)| u.bits_eq(*v)))
        );
    }
}

// ------------------------------------------------------------------------------------------------ resume

struct Snap<S> {
    state: Vec<(String, String)>,
    x: Vec<Vec<S>>,
    hist: Vec<Vec<Vec<S>>>,
}

/// Run on `np` PEs with `owner`, recording a full snapshot after every iteration.
fn snap_run<S: Scalar>(
    np: usize,
    fs: Vec<Factor>,
    owner: Vec<u32>,
    mk: impl Fn() -> Synth<S> + Send + Sync + 'static,
    opts: LbfgsOpts,
) -> (RunOut<S>, Vec<Snap<S>>)
where
    Synth<S>: Send,
{
    let n = fs.iter().map(|f| f.pieces as usize).sum::<usize>();
    let outs = sim(np, move |c| {
        let m = StiefelProduct::<S>::new(c, fs.clone(), owner.clone()).unwrap();
        let mut o = mk();
        let mut x = m.random_point(c, 5).unwrap();
        let mut snaps = Vec::new();
        let r = minimize_resumable(
            c,
            &m,
            &mut o,
            &mut x,
            &opts,
            None,
            Vec::new(),
            |_, _, st| {
                let hist = (0..st.history_len())
                    .map(|k| local_pieces(&m, &st.history_vec(k).unwrap()))
                    .collect::<Vec<_>>();
                snaps.push((
                    st.counts().to_state(st.cursor()),
                    local_pieces(&m, st.x()),
                    hist,
                ));
                Ok(())
            },
        );
        let o = r.unwrap_or_else(|e| panic!("{e}"));
        (
            o.result.f.to_bits(),
            o.stats.counts,
            format!("{:?}", o.result.stop),
            local_pieces(&m, &x),
            snaps,
        )
    });
    let k = outs[0].4.len();
    let mut snaps = Vec::new();
    for i in 0..k {
        let x = assemble(n, outs.iter().map(|o| o.4[i].1.clone()));
        let nh = outs[0].4[i].2.len();
        let hist = (0..nh)
            .map(|h| assemble(n, outs.iter().map(|o| o.4[i].2[h].clone())))
            .collect();
        snaps.push(Snap {
            state: outs[0].4[i].0.clone(),
            x,
            hist,
        });
    }
    let (f, counts, stop) = (outs[0].0, outs[0].1.clone(), outs[0].2.clone());
    (
        RunOut {
            f,
            counts,
            stop,
            x: assemble(n, outs.into_iter().map(|o| o.3)),
        },
        snaps,
    )
}

#[allow(clippy::too_many_arguments)]
fn resume_run<S: Scalar>(
    np: usize,
    fs: Vec<Factor>,
    owner: Vec<u32>,
    mk: impl Fn() -> Synth<S> + Send + Sync + 'static,
    opts: LbfgsOpts,
    state: Vec<(String, String)>,
    x: Vec<Vec<S>>,
    hist: Vec<Vec<Vec<S>>>,
    warm: bool,
) -> RunOut<S>
where
    Synth<S>: Send,
{
    let n = fs.iter().map(|f| f.pieces as usize).sum::<usize>();
    let outs = sim(np, move |c| {
        let m = StiefelProduct::<S>::new(c, fs.clone(), owner.clone()).unwrap();
        let mut o = mk();
        let mut xl = scatter(&m, &x);
        let mut start: Start<_, _> = parse_state(&state).unwrap();
        let h: Vec<ProductVec<S>> = if warm {
            start.cursor = start.cursor.drop_history();
            Vec::new()
        } else {
            hist.iter().map(|v| scatter(&m, v)).collect()
        };
        let r = minimize_resumable(c, &m, &mut o, &mut xl, &opts, Some(start), h, |_, _, _| {
            Ok(())
        });
        let o = r.unwrap_or_else(|e| panic!("{e}"));
        assert!(o.resumed);
        (
            o.result.f.to_bits(),
            o.stats.counts,
            format!("{:?}", o.result.stop),
            local_pieces(&m, &xl),
        )
    });
    let (f, counts, stop) = (outs[0].0, outs[0].1.clone(), outs[0].2.clone());
    RunOut {
        f,
        counts,
        stop,
        x: assemble(n, outs.into_iter().map(|o| o.3)),
    }
}

#[test]
fn resume_is_bitwise_at_every_iteration() {
    let fs = vec![
        Factor::new(300, 3),
        Factor::new(120, 2).with_weight(1.5).with_pieces(1),
        Factor::new(80, 4),
    ];
    let cases: Vec<(LbfgsOpts, bool)> = vec![
        // a re-orthonormalisation boundary every third iteration
        (
            LbfgsOpts::new(1e-9, 2000)
                .with_memory(4)
                .with_reorth_every(3),
            false,
        ),
        // noise mode, Wolfe, Qr, an f32 history, nonmonotone
        (
            LbfgsOpts::new(1e-9, 2000)
                .with_memory(3)
                .with_line_search(LineSearch::WOLFE)
                .with_retraction(Retraction::Qr)
                .with_history(HistoryPrecision::F32)
                .with_nonmonotone(4)
                .with_value_noise(ValueNoise::Relative(1e-6)),
            true,
        ),
    ];
    for (opts, c) in cases {
        let fs2 = fs.clone();
        let mk = move || brockett_obj::<c64>(&fs2, 6);
        // written on 3 PEs, resumed on 2 under another owner map
        let (full, snaps) = snap_run::<c64>(3, fs.clone(), vec![2, 0, 1], mk.clone(), opts.clone());
        assert_eq!(full.stop, "Gradient");
        assert!(snaps.len() > 5);
        if c {
            assert!(full.counts.noise_mode_iters > 0);
        } else {
            assert!(full.counts.reorths > 0);
        }
        for (i, s) in snaps.iter().enumerate() {
            let r = resume_run::<c64>(
                2,
                fs.clone(),
                vec![1, 1, 0],
                mk.clone(),
                opts.clone(),
                s.state.clone(),
                s.x.clone(),
                s.hist.clone(),
                false,
            );
            assert_same(&full, &r, &format!("resume after iteration {}", i + 1));
        }
    }
}

#[test]
fn warm_restart_converges_and_is_recorded() {
    let fs = small_factors();
    let fs2 = fs.clone();
    let mk = move || brockett_obj::<f64>(&fs2, 6);
    let opts = LbfgsOpts::new(1e-9, 1000).with_memory(6);
    let (full, snaps) = snap_run::<f64>(2, fs.clone(), vec![0, 1, 1, 0], mk.clone(), opts.clone());
    let k = snaps.len() / 2;
    let s = &snaps[k];
    let r = resume_run::<f64>(
        3,
        fs.clone(),
        vec![2, 2, 0, 1],
        mk,
        opts,
        s.state.clone(),
        s.x.clone(),
        Vec::new(),
        true,
    );
    assert_eq!(r.stop, "Gradient");
    assert_eq!(r.counts.warm_restarts, 1);
    assert!(r.counts.rebuild_iters > 0);
    assert!(
        (f64::from_bits(r.f) - f64::from_bits(full.f)).abs()
            < 1e-10 * f64::from_bits(full.f).abs().max(1.0)
    );
}

fn tmpdir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("ls-s2-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

#[test]
fn checkpoint_files_full_and_x_only() {
    let fs = vec![Factor::new(300, 3), Factor::new(80, 4).with_weight(2.0)];
    let opts = LbfgsOpts::new(1e-9, 300).with_memory(4);
    for full in [true, false] {
        let dir = tmpdir(if full { "full" } else { "x" });
        let stop_at = 7u64;
        // write on 3 PEs (verify on), stop after `stop_at` iterations
        let (fs1, o1, d1) = (fs.clone(), opts.clone(), dir.clone());
        let written = sim(3, move |c| {
            let m = StiefelProduct::<f64>::new(c, fs1.clone(), vec![2, 0]).unwrap();
            let cfg = CheckpointConfig::new(d1.clone(), 1)
                .with_slots(Slots::Two)
                .with_verify(true);
            let mut ck = LbfgsCheckpoint::new(c, &m, &o1, cfg, full).unwrap();
            let mut o = brockett_obj::<f64>(&fs1, 6);
            let mut x = m.random_point(c, 5).unwrap();
            let r = minimize_resumable(c, &m, &mut o, &mut x, &o1, None, Vec::new(), |_, c, st| {
                ck.write(c, &st)?;
                if st.cursor().iter() == stop_at {
                    Err("stop".into())
                } else {
                    Ok(())
                }
            });
            assert!(matches!(r, Err(SolverError::Callback(_))));
        });
        drop(written);
        // only the newest complete checkpoint is kept
        let n_ckpt = std::fs::read_dir(&dir)
            .unwrap()
            .filter(|e| e.as_ref().unwrap().file_type().unwrap().is_dir())
            .count();
        assert!(n_ckpt <= 1, "{n_ckpt} checkpoint directories");
        // resume on 2 PEs under another owner map
        let (fs2, o2, d2) = (fs.clone(), opts.clone(), dir.clone());
        let res = sim(2, move |c| {
            let m = StiefelProduct::<f64>::new(c, fs2.clone(), vec![1, 1]).unwrap();
            let cfg = CheckpointConfig::new(d2.clone(), 1)
                .with_slots(Slots::Two)
                .with_verify(true);
            let mut ck = LbfgsCheckpoint::new(c, &m, &o2, cfg, full).unwrap();
            let l = ck.load(c, &m).unwrap().expect("a checkpoint");
            assert!(l.remapped);
            assert_eq!(l.start.cursor.iter(), stop_at);
            assert_eq!(l.start.cursor.history_dropped(), !full);
            let mut x = l.x;
            let mut o = brockett_obj::<f64>(&fs2, 6);
            let r = minimize_resumable(
                c,
                &m,
                &mut o,
                &mut x,
                &o2,
                Some(l.start),
                l.history,
                |_, _, _| Ok(()),
            )
            .unwrap();
            (r.result.f.to_bits(), r.stats.counts, local_pieces(&m, &x))
        });
        let (fs3, o3) = (fs.clone(), opts.clone());
        let base = sim(1, move |c| {
            let m = StiefelProduct::<f64>::new(c, fs3.clone(), vec![0, 0]).unwrap();
            let mut o = brockett_obj::<f64>(&fs3, 6);
            let mut x = m.random_point(c, 5).unwrap();
            let r = minimize(c, &m, &mut o, &mut x, &o3).unwrap();
            (r.result.f.to_bits(), r.stats.counts, local_pieces(&m, &x))
        });
        if full {
            assert_eq!(res[0].0, base[0].0);
            assert!(
                res[0].1.bitwise_eq(&base[0].1),
                "{:?}\n{:?}",
                res[0].1,
                base[0].1
            );
            let a = assemble(2, res.iter().map(|r| r.2.clone()));
            assert!(bits_eq(&a, &assemble(2, base.iter().map(|r| r.2.clone()))));
        } else {
            assert_eq!(res[0].1.warm_restarts, 1);
            let (fa, fb) = (f64::from_bits(res[0].0), f64::from_bits(base[0].0));
            assert!((fa - fb).abs() < 1e-10 * fb.abs().max(1.0));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

// ------------------------------------------------------------------------------------------------ manifold, split

#[test]
fn manifold_operations() {
    let fs = big_factors();
    let outs = sim(4, move |c| {
        let m = StiefelProduct::<c64>::new(c, fs.clone(), vec![3, 0, 3, 1, 2, 0]).unwrap();
        let x = m.random_point(c, 9).unwrap();
        let d = m.ortho_defect(c, &x).unwrap();
        // a projected random vector is tangent: <x_i, P v> skew per factor => <P v, x> = 0 for real parts
        let mut v = m.zeros();
        for (&j, s) in m.local_pieces().iter().zip(v.slices_mut()) {
            for (i, e) in s.iter_mut().enumerate() {
                *e = rnd_s(j as u64, i as u64);
            }
        }
        m.project(c, &x, &mut v).unwrap();
        let ip = m.inner(c, &x, &v).unwrap();
        let mut y = m.zeros();
        m.retract(c, Retraction::Polar, &x, &v, 0.3, &mut y)
            .unwrap();
        let dy = m.ortho_defect(c, &y).unwrap();
        m.retract(c, Retraction::Qr, &x, &v, 0.3, &mut y).unwrap();
        let dq = m.ortho_defect(c, &y).unwrap();
        (d, ip, dy, dq)
    });
    for o in &outs {
        assert!(
            o.0 < 1e-13 && o.1.abs() < 1e-10 && o.2 < 1e-13 && o.3 < 1e-13,
            "{o:?}"
        );
        assert_eq!(o.0.to_bits(), outs[0].0.to_bits());
    }
}

#[test]
fn split_gives_member_communicators() {
    let outs = sim(5, |c| {
        let sub = c.split(&[1, 3, 4]).unwrap();
        let r = sub.map(|mut s| {
            let mut v = [c.rank() as f64];
            s.allreduce_sum(&mut v).unwrap();
            (s.rank(), s.size(), v[0])
        });
        // a second split with the same members is a different communicator
        let again = c.split(&[1, 3, 4]).unwrap().map(|s| s.size());
        let bad = c.split(&[3, 1]).is_err();
        (r, again, bad)
    });
    assert_eq!(outs[0].0, None);
    assert_eq!(outs[1].0, Some((0, 3, 8.0)));
    assert_eq!(outs[3].0, Some((1, 3, 8.0)));
    assert_eq!(outs[4].0, Some((2, 3, 8.0)));
    assert!(outs.iter().all(|o| o.2));
    let _ = Comm::size(&SerialComm);
}
