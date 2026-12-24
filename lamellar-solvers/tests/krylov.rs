//! The propagator against exact answers and its contract (serial): accuracy for `Unitary` and `Diffusive`, norm
//! conservation, time reversal, lucky breakdown, the error variants (no progress, a zero last coefficient, NaN,
//! operator and callback errors), determinism across rayon pools and `par`, and resumability at every step.

mod common;
use common::*;
use lamellar_solvers::krylov::*;
use lamellar_solvers::{CallbackError, c64};
use std::sync::mpsc;
use std::time::Duration;

fn run<Op: HermitianOperator>(
    op: &mut Op,
    psi0: &[c64],
    times: &[f64],
    opts: KrylovOpts,
) -> (Vec<Vec<c64>>, KrylovCounts) {
    let mut psi = psi0.to_vec();
    let mut outs = Vec::new();
    let st = evolve(op, &mut SerialComm, &mut psi, times, &opts, |_, _, _, x| {
        outs.push(x.to_vec());
        Ok(())
    })
    .map_err(|e| format!("{e}"))
    .unwrap();
    assert!(!st.resumed);
    assert_eq!(st.result.ti, times.len());
    assert_eq!(bits(&psi), bits(outs.last().unwrap()));
    (outs, st.stats.counts)
}

#[test]
fn chain_unitary_and_diffusive_exact() {
    for unitary in [true, false] {
        let mut op = Chain {
            n: 60,
            j: 1.0,
            mu: 0.3,
        };
        let psi0 = unit(60, 17);
        let times = [0.0, 0.25, 1.0, 3.5, 7.0];
        let ev = if unitary {
            Evolution::Unitary
        } else {
            Evolution::Diffusive
        };
        let mu = if unitary { 0.3 } else { 2.5 }; // diffusive: positive semidefinite (mu >= 2 J)
        op.mu = mu;
        let tol = 1e-11;
        let (outs, st) = run(
            &mut op,
            &psi0,
            &times,
            KrylovOpts::new(20, tol).with_evolution(ev),
        );
        for (k, &t) in times.iter().enumerate() {
            let ex = op.exact(&psi0, t, unitary);
            let d = max_diff(&outs[k], &ex);
            assert!(d <= st.builds as f64 * tol + 1e-13, "{ev:?} t = {t}: {d:e}");
        }
        assert!(st.max_err <= tol);
        if unitary {
            assert!(st.max_norm_drift <= st.builds as f64 * tol + 1e-13);
        }
    }
}

#[test]
fn random_dense_against_faer() {
    for (seed, real) in [(1u64, false), (2, true)] {
        let mut op = Dense::random(40, seed, real);
        let mut r = Rng(seed + 100);
        let psi0: Vec<c64> = (0..40).map(|_| r.c()).collect();
        let times = [0.5, 2.0, 5.0];
        for reorth in [
            Reorth::Full2,
            Reorth::Adaptive {
                eta: std::f64::consts::FRAC_1_SQRT_2,
            },
        ] {
            let tol = 1e-10;
            let (outs, st) = run(
                &mut op,
                &psi0,
                &times,
                KrylovOpts::new(15, tol).with_reorth(reorth),
            );
            for (k, &t) in times.iter().enumerate() {
                let d = max_diff(&outs[k], &op.exact(&psi0, t, true));
                assert!(
                    d <= st.builds as f64 * tol + 1e-12,
                    "{reorth:?} t = {t}: {d:e}"
                );
            }
        }
    }
}

#[test]
fn time_reversal() {
    let mut op = Chain {
        n: 50,
        j: 1.0,
        mu: 0.0,
    };
    let psi0 = unit(50, 3);
    let (outs, _) = run(&mut op, &psi0, &[4.0], KrylovOpts::new(20, 1e-12));
    let mut back = Chain {
        n: 50,
        j: -1.0,
        mu: 0.0,
    };
    let (outs2, st) = run(&mut back, &outs[0], &[4.0], KrylovOpts::new(20, 1e-12));
    assert!(max_diff(&outs2[0], &psi0) <= 2.0 * st.builds as f64 * 1e-12 + 1e-13);
}

#[test]
fn lucky_breakdown_is_exact() {
    // a vector in a 2-dimensional invariant subspace: |0> + |1> of a 2-site chain embedded in a diagonal operator
    struct TwoLevel;
    impl DistOperator for TwoLevel {
        fn global_len(&self) -> u64 {
            6
        }
        fn local_range(&self) -> std::ops::Range<u64> {
            0..self.global_len()
        }
    }

    impl HermitianOperator for TwoLevel {
        type Error = std::convert::Infallible;
        fn apply(&mut self, x: &[c64], y: &mut [c64]) -> Result<(), Self::Error> {
            y[0] = x[1];
            y[1] = x[0];
            for i in 2..6 {
                y[i] = x[i] * (i as f64);
            }
            Ok(())
        }
    }
    let psi0 = unit(6, 0);
    let (outs, st) = run(
        &mut TwoLevel,
        &psi0,
        &[1.0, 30.0],
        KrylovOpts::new(10, 1e-12),
    );
    assert_eq!(st.builds, 1, "one exact step");
    assert!(st.breakdowns >= 1);
    for (o, t) in outs.iter().zip([1.0f64, 30.0]) {
        assert!((o[0] - c64::new(t.cos(), 0.0)).norm() < 1e-14);
        assert!((o[1] - c64::new(0.0, -t.sin())).norm() < 1e-14);
    }
}

/// Run `f` on a thread and fail if it does not finish within `secs` (a hang is the bug being tested).
fn within<T: Send + 'static>(secs: u64, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(secs))
        .expect("did not finish: the propagator hangs")
}

#[test]
fn no_progress_errors_instead_of_hanging() {
    // an unreachable tolerance at a large t: the bisection's step underflows t + tau == t
    let r = within(60, || {
        let mut op = Chain {
            n: 30,
            j: 1.0,
            mu: 0.0,
        };
        let mut psi = unit(30, 0);
        let mut ev = Evolver::new(KrylovOpts::new(8, 1e-300)).unwrap();
        let start = Some(Start::new(
            Cursor { t: 1e6, ti: 0 },
            KrylovCounts::default(),
        ));
        ev.evolve_resumable(
            &mut op,
            &mut SerialComm,
            &mut psi,
            &[1e6 + 10.0],
            start,
            |_, _, _, _| Ok(()),
            |_, _, _| Ok(()),
        )
        .map(|_| ())
        .map_err(|e| matches!(e, KrylovError::Method(KrylovFailure::StepUnderflow { .. })))
    });
    assert_eq!(r, Err(true));
}

#[test]
fn underflows_unless_exact() {
    let mut op = Chain {
        n: 10,
        j: 1.0,
        mu: 0.0,
    };
    let mut psi = unit(10, 0);
    let r = evolve(
        &mut op,
        &mut SerialComm,
        &mut psi,
        &[1.0],
        &KrylovOpts::new(1, 1e-10),
        |_, _, _, _| Ok(()),
    );
    assert!(matches!(
        r,
        Err(KrylovError::Method(KrylovFailure::StepUnderflow { .. }))
    ));
}

/// H on C^3 with the Lanczos tridiagonal [[a, b, 0], [b, a, c], [0, c, d]] from e_1: with m = 2 the last
/// coefficient is -i e^{-i a tau} sin(b tau), which vanishes at tau = pi / b although the true error does not.
struct VanishingCoefficient;
impl DistOperator for VanishingCoefficient {
    fn global_len(&self) -> u64 {
        3
    }
    fn local_range(&self) -> std::ops::Range<u64> {
        0..self.global_len()
    }
}

impl HermitianOperator for VanishingCoefficient {
    type Error = std::convert::Infallible;
    fn apply(&mut self, x: &[c64], y: &mut [c64]) -> Result<(), Self::Error> {
        let (a, b, c, d) = (0.2, 1.0, 0.8, -0.5);
        y[0] = x[0] * a + x[1] * b;
        y[1] = x[0] * b + x[1] * a + x[2] * c;
        y[2] = x[1] * c + x[2] * d;
        Ok(())
    }
}

#[test]
fn coefficient_zero_guarded() {
    let t = std::f64::consts::PI; // pi / b with b = 1
    let exact = {
        let a = vec![
            c64::new(0.2, 0.0),
            c64::new(1.0, 0.0),
            c64::new(0.0, 0.0),
            c64::new(1.0, 0.0),
            c64::new(0.2, 0.0),
            c64::new(0.8, 0.0),
            c64::new(0.0, 0.0),
            c64::new(0.8, 0.0),
            c64::new(-0.5, 0.0),
        ];
        Dense { n: 3, a }.exact(&unit(3, 0), t, true)
    };
    // m = 2 needs steps of about tol / |c'| here, so a loose tolerance keeps the guarded run short
    let tol = 1e-4;
    let (lead, st_l) = run(
        &mut VanishingCoefficient,
        &unit(3, 0),
        &[t],
        KrylovOpts::new(2, tol),
    );
    let (guard, st_g) = run(
        &mut VanishingCoefficient,
        &unit(3, 0),
        &[t],
        KrylovOpts::new(2, tol).with_estimate(ErrorEstimate::Guarded),
    );
    let dl = max_diff(&lead[0], &exact);
    let dg = max_diff(&guard[0], &exact);
    // the leading estimate accepts the whole interval at its zero: one step, a large true error
    assert_eq!(st_l.builds, 1);
    assert!(dl > 1e-2, "leading: {dl:e}");
    // the guarded one does not
    assert!(st_g.builds > 1);
    assert!(
        dg < 1e-2 && dg < dl / 10.0,
        "guarded: {dg:e} (leading {dl:e})"
    );
}

#[test]
fn nan_is_reported() {
    struct NanAt(usize, usize);
    impl DistOperator for NanAt {
        fn global_len(&self) -> u64 {
            8
        }
        fn local_range(&self) -> std::ops::Range<u64> {
            0..self.global_len()
        }
    }

    impl HermitianOperator for NanAt {
        type Error = std::convert::Infallible;
        fn apply(&mut self, x: &[c64], y: &mut [c64]) -> Result<(), Self::Error> {
            self.1 += 1;
            for i in 0..8 {
                y[i] = x[i] * (i as f64) + if i > 0 { x[i - 1] } else { x[7] };
                y[i] += if i < 7 { x[i + 1] } else { x[0] };
            }
            if self.1 == self.0 {
                y[3] = c64::new(f64::NAN, 0.0);
            }
            Ok(())
        }
    }
    let mut psi = unit(8, 0);
    let r = evolve(
        &mut NanAt(5, 0),
        &mut SerialComm,
        &mut psi,
        &[10.0],
        &KrylovOpts::new(4, 1e-10),
        |_, _, _, _| Ok(()),
    );
    assert!(
        matches!(
            r,
            Err(KrylovError::Method(KrylovFailure::ZeroOrNonFinite {
                what: "lanczos"
            }))
        ),
        "{r:?}"
    );
    let mut z = vec![c64::new(0.0, 0.0); 8];
    let r = evolve(
        &mut NanAt(0, 0),
        &mut SerialComm,
        &mut z,
        &[1.0],
        &KrylovOpts::new(4, 1e-10),
        |_, _, _, _| Ok(()),
    );
    assert!(matches!(
        r,
        Err(KrylovError::Method(KrylovFailure::ZeroOrNonFinite {
            what: "psi"
        }))
    ));
}

#[derive(Debug)]
struct Boom;
impl std::fmt::Display for Boom {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "boom")
    }
}
impl std::error::Error for Boom {}

#[test]
fn operator_and_callback_errors() {
    struct FailAt(Chain, usize, usize);
    impl DistOperator for FailAt {
        fn global_len(&self) -> u64 {
            self.0.n as u64
        }
        fn local_range(&self) -> std::ops::Range<u64> {
            0..self.global_len()
        }
    }

    impl HermitianOperator for FailAt {
        type Error = Boom;
        fn apply(&mut self, x: &[c64], y: &mut [c64]) -> Result<(), Boom> {
            self.2 += 1;
            if self.2 == self.1 {
                return Err(Boom);
            }
            let _ = self.0.apply(x, y);
            Ok(())
        }
    }
    let mut op = FailAt(
        Chain {
            n: 20,
            j: 1.0,
            mu: 0.0,
        },
        25,
        0,
    );
    let mut psi = unit(20, 0);
    let r = evolve(
        &mut op,
        &mut SerialComm,
        &mut psi,
        &[100.0],
        &KrylovOpts::new(10, 1e-10),
        |_, _, _, _| Ok(()),
    );
    assert!(matches!(r, Err(KrylovError::Operator(Boom))));
    let mut op = Chain {
        n: 20,
        j: 1.0,
        mu: 0.0,
    };
    let mut psi = unit(20, 0);
    let mut k = 0;
    let r = evolve(
        &mut op,
        &mut SerialComm,
        &mut psi,
        &[0.0, 1.0, 2.0],
        &KrylovOpts::new(10, 1e-10),
        |_, _, _, _| {
            k += 1;
            if k == 2 {
                Err(Box::new(Boom) as CallbackError)
            } else {
                Ok(())
            }
        },
    );
    assert!(matches!(r, Err(KrylovError::Callback(_))));
}

#[test]
fn argument_errors() {
    let mut op = Chain {
        n: 5,
        j: 1.0,
        mu: 0.0,
    };
    let mut psi = unit(4, 0);
    let ok = |_: &mut Chain, _: &mut SerialComm, _: f64, _: &[c64]| -> Result<(), CallbackError> {
        Ok(())
    };
    assert!(matches!(
        evolve(
            &mut op,
            &mut SerialComm,
            &mut psi,
            &[1.0],
            &KrylovOpts::new(5, 1e-10),
            ok
        ),
        Err(KrylovError::Shape {
            what: "psi",
            expected: 5,
            got: 4
        })
    ));
    let mut psi = unit(5, 0);
    for times in [&[2.0, 1.0][..], &[-1.0], &[f64::NAN]] {
        assert!(matches!(
            evolve(
                &mut op,
                &mut SerialComm,
                &mut psi,
                times,
                &KrylovOpts::new(5, 1e-10),
                ok
            ),
            Err(KrylovError::InvalidInput(_))
        ));
    }
    for o in [
        KrylovOpts::new(0, 1e-10),
        KrylovOpts::new(5, 0.0),
        KrylovOpts::new(5, 1e-10).with_reorth(Reorth::Adaptive { eta: 2.0 }),
    ] {
        assert!(matches!(
            evolve(&mut op, &mut SerialComm, &mut psi, &[1.0], &o, ok),
            Err(KrylovError::InvalidOpts(_))
        ));
    }
    assert!(Evolver::new(KrylovOpts::new(0, 1.0)).is_err());
    // no times: nothing to do
    let st = evolve(
        &mut op,
        &mut SerialComm,
        &mut psi,
        &[],
        &KrylovOpts::new(5, 1e-10),
        ok,
    )
    .unwrap();
    assert_eq!(st.stats.counts.builds, 0);
}

#[cfg(feature = "rayon")]
#[test]
fn bitwise_across_pools_and_par() {
    // n > VCHUNK so that the chunked reductions matter
    let n = 3 * lamellar_solvers::VCHUNK + 123;
    let mut r = Rng(5);
    let psi0: Vec<c64> = (0..n).map(|_| r.c()).collect();
    let times = [0.5, 1.5, 3.0];
    let mut reference = None;
    for threads in [1usize, 2, 4, 8] {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .unwrap();
        for par in [true, false] {
            let mut op = Chain { n, j: 1.0, mu: 0.1 };
            let opts = KrylovOpts::new(16, 1e-10).with_par(par);
            let (outs, st) = pool.install(|| run(&mut op, &psi0, &times, opts));
            let b: Vec<_> = outs.iter().map(|o| bits(o)).collect();
            match &reference {
                None => reference = Some((b, st)),
                Some((rb, rst)) => {
                    assert_eq!(&b, rb, "threads {threads}, par {par}");
                    assert!(st.bitwise_eq(rst));
                }
            }
        }
    }
}

#[test]
fn resume_at_every_step_is_bitwise() {
    let n = 80;
    let psi0 = unit(n, 40);
    let times: Vec<f64> = (0..=12).map(|i| i as f64 * 0.75).collect();
    let opts = KrylovOpts::new(8, 1e-10);
    // uninterrupted, saving every step end
    let mut saved = Vec::new();
    let outs = std::cell::RefCell::new(Vec::new());
    let mut psi = psi0.clone();
    let mut ev = Evolver::new(opts.clone()).unwrap();
    let st = ev
        .evolve_resumable(
            &mut Chain { n, j: 1.0, mu: 0.0 },
            &mut SerialComm,
            &mut psi,
            &times,
            None,
            |_, _, t, x| {
                outs.borrow_mut().push((t.to_bits(), bits(x)));
                Ok(())
            },
            |_, _, s| {
                saved.push((
                    s.cursor,
                    s.psi.to_vec(),
                    s.counts().clone(),
                    outs.borrow().len(),
                ));
                Ok(())
            },
        )
        .unwrap();
    let outs = outs.into_inner();
    assert!(saved.len() >= 3, "several steps");
    for (cur, p, s, nout) in &saved {
        let mut psi = p.clone();
        let mut more = Vec::new();
        let st2 = Evolver::new(opts.clone())
            .unwrap()
            .evolve_resumable(
                &mut Chain { n, j: 1.0, mu: 0.0 },
                &mut SerialComm,
                &mut psi,
                &times,
                Some(Start::new(*cur, s.clone())),
                |_, _, t, x| {
                    more.push((t.to_bits(), bits(x)));
                    Ok(())
                },
                |_, _, _| Ok(()),
            )
            .unwrap();
        assert_eq!(&outs[*nout..], &more[..], "resumed at t = {}", cur.t);
        assert!(st2.resumed);
        assert!(st2.stats.counts.bitwise_eq(&st.stats.counts));
    }
}

#[test]
fn check_agreement_serial_is_free() {
    let mut op = Chain {
        n: 30,
        j: 1.0,
        mu: 0.0,
    };
    let psi0 = unit(30, 0);
    let (a, _) = run(&mut op, &psi0, &[2.0], KrylovOpts::new(10, 1e-10));
    let (b, _) = run(
        &mut op,
        &psi0,
        &[2.0],
        KrylovOpts::new(10, 1e-10).with_check_agreement(true),
    );
    assert_eq!(bits(&a[0]), bits(&b[0]));
}

#[test]
fn energy_and_norm() {
    let mut op = Chain {
        n: 10,
        j: 1.0,
        mu: 0.5,
    };
    let x = unit(10, 4);
    let (e, n2) = energy(&mut op, &mut SerialComm, &x, true).unwrap();
    assert_eq!((e, n2), (0.5, 1.0));
    assert_eq!(norm2(&mut SerialComm, &x, false).unwrap(), 1.0);
}

/// The chain with a native block kernel: each column accumulated in `apply`'s order (bitwise equal), or, with
/// `reorder`, in another order (not bitwise equal in general).
struct BlockChain {
    c: Chain,
    reorder: bool,
}

impl DistOperator for BlockChain {
    fn global_len(&self) -> u64 {
        self.c.n as u64
    }
    fn local_range(&self) -> std::ops::Range<u64> {
        0..self.global_len()
    }
}

impl HermitianOperator for BlockChain {
    type Error = std::convert::Infallible;
    fn apply(&mut self, x: &[c64], y: &mut [c64]) -> Result<(), Self::Error> {
        self.c.apply(x, y)
    }
    fn apply_block(&mut self, b: usize, x: &[c64], y: &mut [c64]) -> Result<(), Self::Error> {
        let (n, j, mu) = (self.c.n, self.c.j, self.c.mu);
        for i in 0..n {
            for k in 0..b {
                let at = |r: usize| x[r * b + k];
                y[i * b + k] = if self.reorder {
                    let mut s = c64::new(0.0, 0.0);
                    if i + 1 < n {
                        s += at(i + 1) * j;
                    }
                    if i > 0 {
                        s += at(i - 1) * j;
                    }
                    s + at(i) * mu
                } else {
                    let mut s = at(i) * mu;
                    if i > 0 {
                        s += at(i - 1) * j;
                    }
                    if i + 1 < n {
                        s += at(i + 1) * j;
                    }
                    s
                };
            }
        }
        Ok(())
    }
}

#[test]
fn apply_block_default_override_and_check() {
    let mut r = Rng(9);
    let n = 37;
    for b in [1usize, 2, 5] {
        let x: Vec<c64> = (0..n * b).map(|_| r.c()).collect();
        // the default (column loop) and a bitwise-equal override
        let mut d = Chain { n, j: 0.7, mu: 0.3 };
        assert!(check_apply_block(&mut d, &mut SerialComm, b, &x).unwrap());
        let mut o = BlockChain {
            c: Chain { n, j: 0.7, mu: 0.3 },
            reorder: false,
        };
        assert!(check_apply_block(&mut o, &mut SerialComm, b, &x).unwrap());
        let (mut y1, mut y2) = (vec![Z; n * b], vec![Z; n * b]);
        d.apply_block(b, &x, &mut y1).unwrap();
        o.apply_block(b, &x, &mut y2).unwrap();
        assert_eq!(bits(&y1), bits(&y2));
        // apply through a block of width b, and the &mut forwarding impl
        let mut y3 = vec![Z; n];
        apply_via_block(&mut &mut o, b, &x[..n], &mut y3).unwrap();
        let mut y4 = vec![Z; n];
        d.apply(&x[..n], &mut y4).unwrap();
        assert_eq!(bits(&y3), bits(&y4));
    }
    // an override that sums in another order is caught (random data: some column differs in the last bit)
    let x: Vec<c64> = (0..n * 4).map(|_| r.c()).collect();
    let mut bad = BlockChain {
        c: Chain { n, j: 0.7, mu: 0.3 },
        reorder: true,
    };
    assert!(!check_apply_block(&mut bad, &mut SerialComm, 4, &x).unwrap());
    // a wrong length is a Shape error
    assert!(matches!(
        check_apply_block(&mut bad, &mut SerialComm, 2, &x),
        Err(KrylovError::Shape { .. })
    ));
}

/// A layout-only operator for the layout check.
struct Lay {
    r: std::ops::Range<u64>,
    n: u64,
}

impl DistOperator for Lay {
    fn global_len(&self) -> u64 {
        self.n
    }
    fn local_range(&self) -> std::ops::Range<u64> {
        self.r.clone()
    }
}

impl HermitianOperator for Lay {
    type Error = std::convert::Infallible;
    fn apply(&mut self, x: &[c64], y: &mut [c64]) -> Result<(), Self::Error> {
        y.copy_from_slice(x);
        Ok(())
    }
}

#[test]
fn layout_is_checked_at_entry() {
    let p = check_layout::<_, _, KrylovFailure>(&Lay { r: 0..7, n: 7 }, &mut SerialComm).unwrap();
    assert_eq!(p.offsets(), &[0, 7]);
    for (r, n) in [(0..5, 6), (1..6, 6), (0..7, 6)] {
        assert!(matches!(
            check_layout::<_, _, KrylovFailure>(&Lay { r: r.clone(), n }, &mut SerialComm),
            Err(SolverError::Shape { what: "layout", .. })
        ));
        // the propagator refuses it before any other collective call
        let mut op = Lay { r: r.clone(), n };
        let mut psi = vec![c64::new(1.0, 0.0); (r.end - r.start) as usize];
        assert!(matches!(
            evolve(
                &mut op,
                &mut SerialComm,
                &mut psi,
                &[1.0],
                &KrylovOpts::new(4, 1e-10),
                |_, _, _, _| Ok(())
            ),
            Err(KrylovError::Shape { what: "layout", .. })
        ));
    }
}

/// `simd` (default true) against `false`: the same steps and accuracy, results within rounding, the variant recorded
/// (unless `LAMELLAR_SOLVERS_SIMD` overrides both runs).
#[test]
fn simd_option_same_steps_within_rounding() {
    let n = 3 * lamellar_solvers::VCHUNK + 77;
    let mut op = Chain { n, j: 1.0, mu: 0.3 };
    let psi0: Vec<c64> = (0..n)
        .map(|i| c64::new((0.37 * i as f64).sin(), (0.11 * i as f64).cos()) / (n as f64).sqrt())
        .collect();
    let times = [0.0, 0.5, 2.0];
    let on = KrylovOpts::new(20, 1e-11);
    assert!(on.simd);
    let off = on.clone().with_simd(false);
    let mut a = psi0.clone();
    let sa = evolve(
        &mut op,
        &mut SerialComm,
        &mut a,
        &times,
        &on,
        |_, _, _, _| Ok(()),
    )
    .unwrap();
    let mut b = psi0.clone();
    let sb = evolve(
        &mut op,
        &mut SerialComm,
        &mut b,
        &times,
        &off,
        |_, _, _, _| Ok(()),
    )
    .unwrap();
    assert_eq!(sa.stats.kernels, on.kernel_variant());
    assert_eq!(sb.stats.kernels, off.kernel_variant());
    if std::env::var_os("LAMELLAR_SOLVERS_SIMD").is_none() {
        assert_eq!(sb.stats.kernels, KernelVariant::Off);
        // avx2-fma on a CPU with AVX2 + FMA, else the default kernels
        assert!(matches!(
            sa.stats.kernels,
            KernelVariant::Avx2Fma | KernelVariant::Off
        ));
    }
    assert_eq!(sa.stats.counts.steps.len(), sb.stats.counts.steps.len());
    assert_eq!(sa.stats.counts.matvecs, sb.stats.counts.matvecs);
    assert!(max_diff(&a, &b) <= 1e-12, "{:e}", max_diff(&a, &b));
}
