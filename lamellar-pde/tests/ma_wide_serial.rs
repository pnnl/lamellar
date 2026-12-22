//! `MongeAmpereWide` (serial): Oberman's wide stencil.
//!
//! - `directions(w)`: 2, 4 and 8 orthogonal pairs for `w = 1, 2, 3`, every pair orthogonal, the unit directions
//!   first.
//! - The residual vanishes (to rounding) at `u = a |x|² / 2` with `f = a²` (every directional difference is exact
//!   on quadratics, including the boundary-intersection ones), for `w = 1, 2, 3`.
//! - At a nonconvex iterate the Jacobian block is an M-matrix: a positive diagonal, nonpositive off-diagonals and
//!   nonnegative row sums (`∂f/∂u = 0`).
//! - The Jacobian equals the central finite difference of the residual (relative 1e-6) at a smooth convex iterate
//!   with a unique active pair (the step `1e-7` does not change it).
//! - Newton-GMRES with `BlockIlu0` on the assembled Jacobian solves the radial quadratic case from `u = 0` to its
//!   exact solution (1e-9).

use lamellar_pde::bc::FnData;
use lamellar_pde::disc::monge_ampere::wide::directions;
use lamellar_pde::disc::monge_ampere::{FnRhs, MongeAmpereWide};
use lamellar_pde::grid::{Boundary, Grid};
use lamellar_solvers::SolverError;
use lamellar_solvers::comm::SerialComm;
use lamellar_solvers::linear::{BlockIlu0, LinearOpts};
use lamellar_solvers::nonlinear::{NewtonOpts, NonlinearProblem, newton_krylov};

fn grid(n: u64) -> Grid<2> {
    Grid::<2>::cube(n, -1.0, 1.0, Boundary::Dirichlet).unwrap()
}

#[test]
fn direction_pairs() {
    for (w, np) in [(1u8, 2usize), (2, 4), (3, 8)] {
        let (d, p) = directions(w);
        assert_eq!(p.len(), np, "w = {w}");
        assert_eq!(d.len(), 2 * np);
        assert_eq!(&d[..2], &[[0, 1], [1, 0]]);
        for &(i, j) in &p {
            let (a, b) = (d[i], d[j]);
            assert_eq!(a[0] as i32 * b[0] as i32 + a[1] as i32 * b[1] as i32, 0);
        }
    }
}

#[test]
fn residual_vanishes_on_radial_quadratics() {
    let a = 1.3;
    for w in [1u8, 2, 3] {
        let mut p = MongeAmpereWide::serial(
            grid(17),
            w,
            FnRhs(move |_| a * a),
            FnData(move |x: [f64; 2], _| 0.5 * a * (x[0] * x[0] + x[1] * x[1])),
        )
        .unwrap();
        let v: Vec<f64> = p
            .coords()
            .iter()
            .map(|x| 0.5 * a * (x[0] * x[0] + x[1] * x[1]))
            .collect();
        let mut f = vec![0.0; v.len()];
        p.residual(&v, &mut f).unwrap();
        let e = f.iter().fold(0.0f64, |m, x| m.max(x.abs()));
        assert!(e <= 1e-10, "w = {w}: residual {e:e}");
    }
}

#[test]
fn jacobian_is_an_m_matrix() {
    let mut p = MongeAmpereWide::serial(grid(15), 2, FnRhs(|_| 1.0), FnData(|_, _| 0.0)).unwrap();
    // a saddle plus noise: nonconvex
    let v: Vec<f64> = p
        .coords()
        .iter()
        .enumerate()
        .map(|(k, x)| x[0] * x[0] - x[1] * x[1] + 0.05 * (((k * 7919) % 13) as f64 - 6.0))
        .collect();
    p.linearize(&v).unwrap();
    let m = p.jacobian_block();
    for i in 0..m.nrows {
        let (c, w) = m.row(i);
        let mut sum = 0.0;
        for (&c, &w) in c.iter().zip(w) {
            if c as usize == i {
                assert!(w > 0.0, "diagonal {w} at {i}");
            } else {
                assert!(w <= 0.0, "off-diagonal {w} at ({i}, {c})");
            }
            sum += w;
        }
        assert!(
            sum >= -1e-9 * w.iter().fold(0.0f64, |m, x| m.max(x.abs())),
            "row sum {sum} at {i}"
        );
    }
}

#[test]
fn jacobian_against_finite_differences() {
    let ex = |x: [f64; 2]| (0.5 * x[0] * x[0] + 0.3 * x[1] * x[1] + 0.1 * x[0] * x[1]).exp();
    let mut p =
        MongeAmpereWide::serial(grid(19), 2, FnRhs(|_| 1.0), FnData(move |x, _| ex(x))).unwrap();
    let u: Vec<f64> = p.coords().iter().map(|&x| ex(x)).collect();
    let n = u.len();
    let w: Vec<f64> = (0..n)
        .map(|i| ((i * 7919) % 13) as f64 / 6.0 - 1.0)
        .collect();
    p.linearize(&u).unwrap();
    let act = p.active().to_vec();
    let mut jw = vec![0.0; n];
    p.apply_jacobian(&w, &mut jw).unwrap();
    let del = 1e-7;
    let up: Vec<f64> = u.iter().zip(&w).map(|(a, b)| a + del * b).collect();
    let um: Vec<f64> = u.iter().zip(&w).map(|(a, b)| a - del * b).collect();
    for x in [&up, &um] {
        p.linearize(x).unwrap();
        assert_eq!(p.active(), &act[..], "the step changed an active pair");
    }
    let (mut fp, mut fm) = (vec![0.0; n], vec![0.0; n]);
    p.residual(&up, &mut fp).unwrap();
    p.residual(&um, &mut fm).unwrap();
    let scale = jw.iter().fold(0.0f64, |m, x| m.max(x.abs()));
    let e = (0..n).fold(0.0f64, |m, k| {
        m.max(((fp[k] - fm[k]) / (2.0 * del) - jw[k]).abs())
    });
    assert!(
        e <= 1e-6 * scale,
        "J w vs finite difference {e:e} (scale {scale:e})"
    );
}

#[test]
fn newton_ilu_solves_the_radial_quadratic() {
    let a = 1.3;
    let u = move |x: [f64; 2]| 0.5 * a * (x[0] * x[0] + x[1] * x[1]);
    let mut p =
        MongeAmpereWide::serial(grid(31), 2, FnRhs(move |_| a * a), FnData(move |x, _| u(x)))
            .unwrap();
    let mut v = vec![0.0; p.coords().len()];
    let o = newton_krylov(
        &mut p,
        &mut SerialComm,
        &mut v,
        &NewtonOpts::new(1e-12, 40).with_inner(LinearOpts::new(1e-4, 400).with_restart(30)),
        |p: &mut MongeAmpereWide<_, _>| {
            let blk = p.jacobian_block();
            BlockIlu0::new(&*p, &blk).map_err(|_| SolverError::InvalidInput("ilu"))
        },
        None,
        |_, _, _| Ok(()),
    )
    .unwrap();
    let e = p
        .coords()
        .iter()
        .zip(&v)
        .fold(0.0f64, |m, (&x, v)| m.max((u(x) - v).abs()));
    println!(
        "wide radial quadratic: {} Newton iterations, inner {:?}, error {e:e}",
        o.result.iters, o.stats.counts.inner_iters
    );
    assert!(e <= 1e-9, "error {e:e}");
}
