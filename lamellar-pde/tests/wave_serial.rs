//! Case 4 smoke (serial): leapfrog and Newmark from a standing wave of the FD2 Laplacian on 15^2 points, mode (1, 2).
//! The report's checks pass (error below the phase-error bound, energy drift below its bound), and the time error
//! against `cos(ω_h t) φ_k` is second order in `dt` (`2 +- 0.2`; the space error is absent by construction).
//! Without the energy monitor leapfrog does no reduction per step.

use lamellar_pde::cases::wave_box::{Spec, Wave, run};
use lamellar_pde::grid::field;
use lamellar_pde::stencil::FdOrder;
use lamellar_solvers::comm::SerialComm;
use lamellar_solvers::time::Scheme;

#[test]
fn standing_wave_orders_and_energy() {
    for scheme in [
        Scheme::Leapfrog,
        Scheme::Newmark {
            beta: 0.25,
            gamma: 0.5,
        },
    ] {
        let mut errs = Vec::new();
        for k in [20.0, 40.0, 80.0] {
            let sp = Spec::<2>::new(15, [1, 2], FdOrder::Fd2)
                .with_scheme(scheme)
                .with_dt(0.5 / k);
            let mut w = Wave::serial(&sp).unwrap();
            let (r, u) = run(&mut w, &mut SerialComm, &sp).unwrap();
            assert!(r.passed(), "{scheme:?} dt {}: {}", sp.dt, r.to_json());
            let lay = w.layout().clone();
            let c = (sp.omega2().sqrt() * sp.t_end).cos();
            let mut ex = vec![0.0; lay.local_len()];
            field::fill(&lay, &mut ex, |x| c * sp.mode(x)).unwrap();
            errs.push(
                u.iter()
                    .zip(&ex)
                    .map(|(a, b)| (a - b).abs())
                    .fold(0.0, f64::max),
            );
        }
        for w in errs.windows(2) {
            let o = (w[0] / w[1]).log2();
            assert!(
                (1.8..=2.2).contains(&o),
                "{scheme:?}: order {o} from {errs:?}"
            );
        }
    }
}

/// The leapfrog step limit and the mode range are checked.
#[test]
fn wave_spec_checks() {
    assert!(Spec::<2>::new(15, [1, 2], FdOrder::Fd2).validate().is_ok());
    assert!(Spec::<2>::new(15, [0, 2], FdOrder::Fd2).validate().is_err());
    assert!(
        Spec::<2>::new(15, [1, 2], FdOrder::Fd2)
            .with_dt(0.05)
            .validate()
            .is_err()
    );
}

/// A serial communicator that counts its collective calls.
#[derive(Default)]
struct Counting(usize);
impl lamellar_solvers::comm::Comm for Counting {
    fn rank(&self) -> usize {
        0
    }
    fn size(&self) -> usize {
        1
    }
    fn allreduce_sum(&mut self, b: &mut [f64]) -> Result<(), lamellar_solvers::comm::CommError> {
        self.0 += 1;
        SerialComm.allreduce_sum(b)
    }
    fn barrier(&mut self) -> Result<(), lamellar_solvers::comm::CommError> {
        self.0 += 1;
        Ok(())
    }
    fn allreduce_u64(
        &mut self,
        b: &mut [u64],
        op: lamellar_solvers::comm::ReduceOp,
    ) -> Result<(), lamellar_solvers::comm::CommError> {
        self.0 += 1;
        SerialComm.allreduce_u64(b, op)
    }
}

/// Without the monitor, leapfrog does no reduction per step: the collective count of a run to `2 t` equals that of a
/// run to `t`; the state equals the monitored run's bitwise (the monitor only reads it), and the end-energy check
/// passes.
#[test]
fn unmonitored_leapfrog_does_no_reduction_per_step() {
    let base = Spec::<2>::new(15, [1, 2], FdOrder::Fd2).with_dt(0.5 / 40.0);
    let count = |sp: &Spec<2>| {
        let mut w = Wave::serial(sp).unwrap();
        let mut c = Counting::default();
        let (r, u) = run(&mut w, &mut c, sp).unwrap();
        assert!(r.passed(), "{}", r.to_json());
        (c.0, u)
    };
    let (n1, u1) = count(&base.clone().with_monitor(false));
    let (n2, _) = count(&base.clone().with_monitor(false).with_t_end(1.0));
    assert_eq!(n1, n2, "collectives grow with the steps");
    let (nm, um) = count(&base);
    assert!(
        nm > n1 + 19,
        "the monitor costs one reduction per step: {nm} vs {n1}"
    );
    assert!(u1.iter().zip(&um).all(|(a, b)| a.to_bits() == b.to_bits()));
}
