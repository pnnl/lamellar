//! Case 4 smoke (serial): leapfrog and Newmark from a standing wave of the FD2 Laplacian on 15^2 points, mode (1, 2).
//! The report's checks pass (error below the phase-error bound, energy drift below its bound), and the time error
//! against `cos(ω_h t) φ_k` is second order in `dt` (`2 +- 0.2`; the space error is absent by construction).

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
