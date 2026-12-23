//! RK4, leapfrog and Newmark (serial) on eigenmodes of `A = tridiag(-1, 2, -1)` (n = 31, eigenvalues
//! `2 - 2 cos(pi k / 32)` in (0, 4)), against the exact modal solutions:
//!
//! - RK4 on `u' = -A u`: fourth order in `dt` (`4 +- 0.3`; the asymptotic error is `C dt^4`, and the errors stay
//!   above 1e-9, far from rounding).
//! - Leapfrog and Newmark (average acceleration) on `u'' = -A u`: second order (`2 +- 0.2`).
//! - Newmark's energy `(|v|^2 + <u, A u>) / 2` is conserved to the inner tolerance (drift <= 1e-10 E_0 with inner
//!   solves to 1e-13; the scheme conserves it exactly in exact arithmetic).
//! - A Newmark resume from every step is bitwise.
//! - Without a checkpoint callback (`run`, `run_second_order_fresh`) RK4 and leapfrog on an infallible problem do
//!   no reduction per step: the count of collective calls does not change with the number of steps. With a
//!   `ckpt` callback each step adds one agreement.
//! - `Checkpointer::for_time` / `write_time` / `load_time`: CN and RK4 runs killed after a step resume bitwise; other
//!   options or times are refused, `par` is not part of the identity; Newmark resumes bitwise from the `[f64; 2]` block
//!   of `write_time2`.

use lamellar_solvers::comm::{Comm, CommError, ReduceOp, SerialComm};
use lamellar_solvers::krylov::DistOperator;
use lamellar_solvers::linear::{Identity, Jacobi, LinearOperator, LinearOpts, OpProps, Shifted};
use lamellar_solvers::scalar::slices_bits_eq;
use lamellar_solvers::time::{
    Integrator, Monitor, Scheme, SecondOrder, SemiDiscrete, StiffnessOperator, TimeOpts,
    parse_state,
};
use std::convert::Infallible;

const N: usize = 31;

struct Heat;
impl DistOperator for Heat {
    fn global_len(&self) -> u64 {
        N as u64
    }
    fn local_range(&self) -> std::ops::Range<u64> {
        0..N as u64
    }
}
impl LinearOperator<f64> for Heat {
    type Error = Infallible;
    fn apply(&mut self, x: &[f64], y: &mut [f64]) -> Result<(), Infallible> {
        for i in 0..N {
            let l = if i > 0 { x[i - 1] } else { 0.0 };
            let r = if i + 1 < N { x[i + 1] } else { 0.0 };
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
impl SecondOrder<f64> for Heat {
    type Error = Infallible;
    fn apply_k(&mut self, u: &[f64], y: &mut [f64]) -> Result<(), Infallible> {
        LinearOperator::apply(self, u, y)
    }
    fn k_diagonal(&self, d: &mut [f64]) -> Option<()> {
        LinearOperator::diagonal(self, d)
    }
}

/// `du/dt = -A u` as the implicit part (RK4 evaluates it explicitly).
struct Prob(Shifted<f64, Heat>);
impl DistOperator for Prob {
    fn global_len(&self) -> u64 {
        N as u64
    }
    fn local_range(&self) -> std::ops::Range<u64> {
        0..N as u64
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

fn lam(k: f64) -> f64 {
    2.0 - 2.0 * (std::f64::consts::PI * k / (N as f64 + 1.0)).cos()
}
fn mode(k: f64, i: usize) -> f64 {
    (std::f64::consts::PI * k * (i as f64 + 1.0) / (N as f64 + 1.0)).sin()
}
fn l2(a: &[f64], b: &[f64]) -> f64 {
    a.iter()
        .zip(b)
        .map(|(x, y)| (x - y).powi(2))
        .sum::<f64>()
        .sqrt()
}
fn orders(errs: &[f64]) -> Vec<f64> {
    errs.windows(2).map(|w| (w[0] / w[1]).log2()).collect()
}

#[test]
fn rk4_is_fourth_order() {
    let u0: Vec<f64> = (0..N).map(|i| mode(8.0, i) + mode(16.0, i)).collect();
    let exact: Vec<f64> = (0..N)
        .map(|i| (-lam(8.0)).exp() * mode(8.0, i) + (-lam(16.0)).exp() * mode(16.0, i))
        .collect();
    let mut errs = Vec::new();
    for dt in [0.2, 0.1, 0.05] {
        let mut p = Prob(Shifted::new(Heat, -1.0, 0.0));
        let mut integ = Integrator::<f64>::new(TimeOpts::new(Scheme::Rk4, dt), N).unwrap();
        let mut m = Identity::new(&p);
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
        // four evaluations of L u per step, no inner solves
        assert_eq!(o.stats.counts.applies, 4 * o.stats.counts.steps);
        assert_eq!(o.stats.counts.inner_iters, 0);
        errs.push(l2(&u, &exact));
    }
    assert!(errs.iter().all(|&e| e > 1e-9), "{errs:?}");
    for o in orders(&errs) {
        assert!((3.7..=4.3).contains(&o), "order {o} from {errs:?}");
    }
}

/// Runs `u'' = -A u` from the modes 8 and 16 at rest to t = 2; returns (u, v, energy drift / E_0).
fn second(scheme: Scheme, dt: f64) -> (Vec<f64>, Vec<f64>, f64) {
    let opts = TimeOpts::new(scheme, dt)
        .with_inner(LinearOpts::new(1e-13, 200))
        .with_monitor_norm(true);
    let mut integ = Integrator::<f64>::new(opts, N).unwrap();
    let mut p = Heat;
    let mut m = Jacobi::new(&integ.newmark_system(StiffnessOperator(&mut p))).unwrap();
    let mut u: Vec<f64> = (0..N).map(|i| mode(8.0, i) + mode(16.0, i)).collect();
    let mut v = vec![0.0; N];
    let o = integ
        .run_second_order(
            &mut p,
            &mut m,
            &mut SerialComm,
            &mut u,
            &mut v,
            &[2.0],
            None,
            |_, _, _, _, _| Ok(()),
            |_, _, _| Ok(()),
        )
        .unwrap();
    let c = &o.stats.counts;
    let e0 = c.monitor0.unwrap();
    (u, v, c.max_monitor_drift / e0)
}

fn exact_wave(t: f64) -> (Vec<f64>, Vec<f64>) {
    let (w8, w16) = (lam(8.0).sqrt(), lam(16.0).sqrt());
    let u = (0..N)
        .map(|i| (w8 * t).cos() * mode(8.0, i) + (w16 * t).cos() * mode(16.0, i))
        .collect();
    let v = (0..N)
        .map(|i| -w8 * (w8 * t).sin() * mode(8.0, i) - w16 * (w16 * t).sin() * mode(16.0, i))
        .collect();
    (u, v)
}

#[test]
fn leapfrog_and_newmark_are_second_order() {
    let (ue, ve) = exact_wave(2.0);
    for scheme in [
        Scheme::Leapfrog,
        Scheme::Newmark {
            beta: 0.25,
            gamma: 0.5,
        },
    ] {
        let mut errs = Vec::new();
        for dt in [0.1, 0.05, 0.025] {
            let (u, v, drift) = second(scheme, dt);
            errs.push(l2(&u, &ue) + l2(&v, &ve));
            if matches!(scheme, Scheme::Newmark { .. }) {
                assert!(drift <= 1e-10, "Newmark energy drift {drift:e}");
            }
        }
        for o in orders(&errs) {
            assert!(
                (1.8..=2.2).contains(&o),
                "{scheme:?}: order {o} from {errs:?}"
            );
        }
    }
}

/// Newmark resumes bitwise from the state after every step, also from state written with the keys from before the
/// monitor rename.
#[test]
fn newmark_resume_is_bitwise() {
    let opts = TimeOpts::new(
        Scheme::Newmark {
            beta: 0.25,
            gamma: 0.5,
        },
        0.1,
    )
    .with_inner(LinearOpts::new(1e-8, 200))
    .with_monitor_norm(true);
    let times = [0.5, 1.0];
    type Snap = (Vec<f64>, Vec<f64>, Vec<(String, String)>);
    type Saved = Vec<Snap>;
    let run = |start: Option<Snap>| {
        let mut integ = Integrator::<f64>::new(opts.clone(), N).unwrap();
        let mut p = Heat;
        let mut m = Jacobi::new(&integ.newmark_system(StiffnessOperator(&mut p))).unwrap();
        let (mut u, mut v, st) = match start {
            Some((u, v, s)) => (u, v, Some(parse_state(&s).unwrap())),
            None => (
                (0..N).map(|i| mode(8.0, i) + mode(16.0, i)).collect(),
                vec![0.0; N],
                None,
            ),
        };
        let mut saved: Saved = Vec::new();
        let o = integ
            .run_second_order(
                &mut p,
                &mut m,
                &mut SerialComm,
                &mut u,
                &mut v,
                &times,
                st,
                |_, _, _, _, _| Ok(()),
                |_, _, s| {
                    saved.push((
                        s.u.to_vec(),
                        s.v.to_vec(),
                        s.stats.counts.to_state(&s.cursor),
                    ));
                    Ok(())
                },
            )
            .unwrap();
        (u, v, o, saved)
    };
    let (u, v, o, saved) = run(None);
    assert_eq!(o.result.step, 10);
    assert_eq!(o.stats.counts.monitor, Some(Monitor::Energy));
    for (k, (su, sv, ss)) in saved.into_iter().enumerate() {
        // the state as written before the monitor rename: old keys, no `tcnt_monitor`
        let old: Vec<(String, String)> = ss
            .iter()
            .filter(|(key, _)| key != "tcnt_monitor")
            .map(|(key, val)| {
                let key = match key.as_str() {
                    "tcnt_monitor0" => "tcnt_norm0".to_string(),
                    "tcnt_max_monitor_drift" => "tcnt_max_norm_drift".to_string(),
                    _ => key.clone(),
                };
                (key, val.clone())
            })
            .collect();
        assert!(parse_state(&old).unwrap().counts.monitor.is_none());
        for s in [ss, old] {
            let (ur, vr, or, _) = run(Some((su.clone(), sv.clone(), s)));
            assert!(or.resumed);
            assert!(
                slices_bits_eq(&ur, &u) && slices_bits_eq(&vr, &v),
                "after step {}",
                k + 1
            );
            assert!(or.stats.counts.bitwise_eq(&o.stats.counts));
        }
    }
}

/// A serial communicator that counts its collective calls.
#[derive(Default)]
struct Counting(usize);
impl Comm for Counting {
    fn rank(&self) -> usize {
        0
    }
    fn size(&self) -> usize {
        1
    }
    fn allreduce_sum(&mut self, buf: &mut [f64]) -> Result<(), CommError> {
        self.0 += 1;
        SerialComm.allreduce_sum(buf)
    }
    fn barrier(&mut self) -> Result<(), CommError> {
        self.0 += 1;
        Ok(())
    }
    fn allreduce_u64(&mut self, buf: &mut [u64], op: ReduceOp) -> Result<(), CommError> {
        self.0 += 1;
        SerialComm.allreduce_u64(buf, op)
    }
}

/// Collective calls of a leapfrog run to `t_end` (dt = 0.05): `ckpt` selects run_second_order with a trivial
/// checkpoint callback, otherwise run_second_order_fresh.
fn leapfrog_collectives(t_end: f64, ckpt: bool) -> (usize, u64) {
    let mut integ = Integrator::<f64>::new(TimeOpts::new(Scheme::Leapfrog, 0.05), N).unwrap();
    let mut p = Heat;
    let mut m = Identity::new(&p);
    let mut u: Vec<f64> = (0..N).map(|i| mode(8.0, i)).collect();
    let mut v = vec![0.0; N];
    let mut c = Counting::default();
    let o = if ckpt {
        integ.run_second_order(
            &mut p,
            &mut m,
            &mut c,
            &mut u,
            &mut v,
            &[t_end],
            None,
            |_, _, _, _, _| Ok(()),
            |_, _, _| Ok(()),
        )
    } else {
        integ.run_second_order_fresh(
            &mut p,
            &mut m,
            &mut c,
            &mut u,
            &mut v,
            &[t_end],
            |_, _, _, _, _| Ok(()),
        )
    }
    .unwrap();
    (c.0, o.stats.counts.steps)
}

/// Collective calls of an RK4 run to `t_end` (dt = 0.05) through `run`, and through `run_resumable` with a
/// trivial checkpoint callback.
fn rk4_collectives(t_end: f64, ckpt: bool) -> (usize, u64) {
    let mut p = Prob(Shifted::new(Heat, -1.0, 0.0));
    let mut integ = Integrator::<f64>::new(TimeOpts::new(Scheme::Rk4, 0.05), N).unwrap();
    let mut m = Identity::new(&p);
    let mut u: Vec<f64> = (0..N).map(|i| mode(8.0, i)).collect();
    let mut c = Counting::default();
    let o = if ckpt {
        integ.run_resumable(
            &mut p,
            &mut m,
            &mut c,
            &mut u,
            &[t_end],
            None,
            |_, _, _, _| Ok(()),
            |_, _, _| Ok(()),
        )
    } else {
        integ.run(
            &mut p,
            &mut m,
            &mut c,
            &mut u,
            &[t_end],
            |_, _, _, _| Ok(()),
        )
    }
    .unwrap();
    (c.0, o.stats.counts.steps)
}

#[test]
fn no_reduction_per_step_without_a_checkpoint() {
    for f in [leapfrog_collectives, rk4_collectives] {
        let (c10, s10) = f(0.5, false);
        let (c20, s20) = f(1.0, false);
        assert_eq!((s10, s20), (10, 20));
        assert_eq!(c10, c20, "collectives grow with the steps: {c10} vs {c20}");
        let (k10, _) = f(0.5, true);
        let (k20, _) = f(1.0, true);
        assert_eq!(k20 - k10, 10, "one agreement per step with a ckpt callback");
        assert_eq!(k10 - c10, 10);
    }
}

// ------------------------------------------------------------------------------------------------ time checkpoints

/// One contiguous block (serial): the regions of `Checkpointer::for_time`.
impl lamellar_solvers::checkpoint::RegionMap for Heat {
    fn kind(&self) -> String {
        "contiguous".into()
    }
    fn region(&self) -> Vec<u64> {
        vec![0, N as u64]
    }
    fn plan(
        &self,
        old: &[&[u64]],
    ) -> Result<Vec<lamellar_solvers::checkpoint::Piece>, &'static str> {
        lamellar_solvers::checkpoint::Contiguous {
            lo: 0,
            len: N as u64,
        }
        .plan(old)
    }
}

fn ckdir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("lstime-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

/// A run of `opts` to the times `[0.5, 1.0]` from mode 8 + mode 16, writing a checkpoint after every step and
/// failing (as a kill would) after writing step `kill`; then a resume. Returns (u, counts) of the uninterrupted run and
/// of the resumed one.
fn time_kill_resume(
    opts: &TimeOpts,
    kill: u64,
    dir: &std::path::Path,
) -> (
    (Vec<f64>, lamellar_solvers::time::TimeCounts),
    (Vec<f64>, lamellar_solvers::time::TimeCounts),
) {
    use lamellar_solvers::checkpoint::{CheckpointConfig, Checkpointer, TimeResume};
    let times = [0.5, 1.0];
    let u0: Vec<f64> = (0..N).map(|i| mode(8.0, i) + mode(16.0, i)).collect();
    let cfg = || CheckpointConfig::new(dir, 7).with_sync(false);
    let run = |u: &mut Vec<f64>, start, kill: Option<u64>| {
        let mut integ = Integrator::<f64>::new(opts.clone(), N).unwrap();
        let mut p = Prob(Shifted::new(Heat, -1.0, 0.0));
        let mut m = Identity::new(&p);
        let mut ck = Checkpointer::for_time(&mut SerialComm, cfg(), &Heat, opts, &times).unwrap();
        integ.run_resumable(
            &mut p,
            &mut m,
            &mut SerialComm,
            u,
            &times,
            start,
            |_, _, _, _| Ok(()),
            |_, c, s| {
                ck.write_time(c, &s, None)?;
                if Some(s.cursor.step) == kill {
                    return Err("killed".into());
                }
                Ok(())
            },
        )
    };
    let mut full = u0.clone();
    let o = run(&mut full, None, None).unwrap();
    let _ = std::fs::remove_dir_all(dir);
    let mut killed = u0.clone();
    assert!(run(&mut killed, None, Some(kill)).is_err());
    let mut u = vec![0.0; N];
    let mut ck = Checkpointer::for_time(&mut SerialComm, cfg(), &Heat, opts, &times).unwrap();
    let start = match ck.load_time(&mut SerialComm, &mut u).unwrap() {
        TimeResume::Resumed { start, .. } => start,
        r => panic!("not resumed: {r:?}"),
    };
    assert_eq!(start.cursor.step, kill);
    let or = run(&mut u, Some(start), None).unwrap();
    assert!(or.resumed);
    ((full, o.stats.counts), (u, or.stats.counts))
}

/// `Checkpointer::for_time` / `write_time` / `load_time`: a CN and an RK4 run killed after a step resume bitwise
/// (state and counters), with the monitor on; a checkpoint of other options or times is refused.
#[test]
fn time_checkpoints_resume_bitwise() {
    use lamellar_solvers::checkpoint::{CheckpointConfig, Checkpointer, CkptError};
    let cases = [
        (
            "cn",
            TimeOpts::crank_nicolson(0.05)
                .with_inner(LinearOpts::new(1e-12, 200))
                .with_monitor_norm(true),
        ),
        (
            "rk4",
            TimeOpts::new(Scheme::Rk4, 0.05).with_monitor_norm(true),
        ),
    ];
    for (name, opts) in cases {
        for kill in [1, 7, 10, 13] {
            let dir = ckdir(&format!("{name}-{kill}"));
            let ((uf, cf), (ur, cr)) = time_kill_resume(&opts, kill, &dir);
            assert!(slices_bits_eq(&uf, &ur), "{name} killed after step {kill}");
            assert!(cf.bitwise_eq(&cr), "{name} counts after step {kill}");
            assert_eq!(cf.monitor, Some(Monitor::Norm));
            if kill == 7 {
                // other options, other times, a Krylov checkpointer: refused
                let mut u = vec![0.0; N];
                let cfg = || CheckpointConfig::new(&dir, 7).with_sync(false);
                let mut other = opts.clone();
                other.dt = 0.025;
                let got =
                    Checkpointer::for_time(&mut SerialComm, cfg(), &Heat, &other, &[0.5, 1.0])
                        .unwrap()
                        .load_time(&mut SerialComm, &mut u);
                assert!(matches!(got, Err(CkptError::OptsMismatch)), "{got:?}");
                let got = Checkpointer::for_time(&mut SerialComm, cfg(), &Heat, &opts, &[0.5, 1.5])
                    .unwrap()
                    .load_time(&mut SerialComm, &mut u);
                assert!(matches!(got, Err(CkptError::TimesMismatch)), "{got:?}");
                // `par` is not part of the identity
                let par = opts.clone().with_par(true);
                let got = Checkpointer::for_time(&mut SerialComm, cfg(), &Heat, &par, &[0.5, 1.0])
                    .unwrap()
                    .load_time(&mut SerialComm, &mut u);
                assert!(got.is_ok(), "{got:?}");
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

/// `write_time2` / `load_time2`: a Newmark run killed after steps 1, 4 and 9 resumes bitwise from the `[f64; 2]`
/// block (state, velocity and counters, energy monitor on).
#[test]
fn second_order_time_checkpoints_resume_bitwise() {
    use lamellar_solvers::checkpoint::{CheckpointConfig, Checkpointer, TimeResume};
    let opts = TimeOpts::new(
        Scheme::Newmark {
            beta: 0.25,
            gamma: 0.5,
        },
        0.1,
    )
    .with_inner(LinearOpts::new(1e-10, 200))
    .with_monitor_norm(true);
    let times = [0.5, 1.0];
    for kill in [1u64, 4, 9] {
        let dir = ckdir(&format!("nm-{kill}"));
        let cfg = || CheckpointConfig::new(&dir, 8).with_sync(false);
        let run = |u: &mut Vec<f64>, v: &mut Vec<f64>, start, kill: Option<u64>| {
            let mut integ = Integrator::<f64>::new(opts.clone(), N).unwrap();
            let mut p = Heat;
            let mut m = Jacobi::new(&integ.newmark_system(StiffnessOperator(&mut p))).unwrap();
            let mut ck =
                Checkpointer::for_time(&mut SerialComm, cfg(), &Heat, &opts, &times).unwrap();
            integ.run_second_order(
                &mut p,
                &mut m,
                &mut SerialComm,
                u,
                v,
                &times,
                start,
                |_, _, _, _, _| Ok(()),
                |_, c, s| {
                    ck.write_time2(c, &s, None)?;
                    if Some(s.cursor.step) == kill {
                        return Err("killed".into());
                    }
                    Ok(())
                },
            )
        };
        let u0: Vec<f64> = (0..N).map(|i| mode(8.0, i) + mode(16.0, i)).collect();
        let (mut uf, mut vf) = (u0.clone(), vec![0.0; N]);
        let of = run(&mut uf, &mut vf, None, None).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let (mut uk, mut vk) = (u0.clone(), vec![0.0; N]);
        assert!(run(&mut uk, &mut vk, None, Some(kill)).is_err());
        let (mut ur, mut vr) = (vec![0.0; N], vec![0.0; N]);
        let mut ck = Checkpointer::for_time(&mut SerialComm, cfg(), &Heat, &opts, &times).unwrap();
        let start = match ck.load_time2(&mut SerialComm, &mut ur, &mut vr).unwrap() {
            TimeResume::Resumed { start, .. } => start,
            r => panic!("not resumed: {r:?}"),
        };
        let or = run(&mut ur, &mut vr, Some(start), None).unwrap();
        assert!(or.resumed);
        assert!(
            slices_bits_eq(&ur, &uf) && slices_bits_eq(&vr, &vf),
            "killed after step {kill}"
        );
        assert!(or.stats.counts.bitwise_eq(&of.stats.counts));
        assert_eq!(or.stats.counts.monitor, Some(Monitor::Energy));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
