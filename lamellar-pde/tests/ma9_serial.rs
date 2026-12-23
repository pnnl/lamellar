//! `MongeAmpere9` (serial): the pieces of the 9-point Monge-Ampère problem.
//!
//! - `project_hessian`: a matrix with eigenvalues `>= eps` is unchanged; an indefinite one gets `(λ_1, eps)` with
//!   its eigenvectors; zero becomes `eps I`.
//! - The residual vanishes (to rounding) at a quadratic `u` with its own Dirichlet data and `f = det D²u` (the
//!   central differences are exact on quadratics), also with a background `u_0` and `v = u - u_0`.
//! - The Jacobian equals the central finite difference of the residual (`δ = 1e-5`, relative 1e-7) at a convex,
//!   non-quadratic iterate, with a right-hand side that depends on `u` and `∇u`.
//! - The initial guess (`Δ_h u = 2 √f`) is exact for `u = a |x|² / 2` (1e-10).
//! - Newton-GMRES with the rediscretized GMG cycle solves a general quadratic case from the initial guess to the
//!   exact solution (1e-9) in at most 8 iterations.

use lamellar_pde::bc::FnData;
use lamellar_pde::disc::monge_ampere::{FnRhs, MaRhs, MongeAmpere9, project_hessian};
use lamellar_pde::grid::{Boundary, Grid};
use lamellar_pde::mg::GmgOpts;
use lamellar_solvers::SolverError;
use lamellar_solvers::comm::SerialComm;
use lamellar_solvers::linear::LinearOpts;
use lamellar_solvers::linear::mg::MgOpts;
use lamellar_solvers::nonlinear::{NewtonOpts, NonlinearProblem, newton_krylov};

fn eig(h: [f64; 3]) -> (f64, f64) {
    let m = 0.5 * (h[0] + h[2]);
    let r = (0.25 * (h[0] - h[2]).powi(2) + h[1] * h[1]).sqrt();
    (m + r, m - r)
}

#[test]
fn hessian_projection() {
    let h = [2.0, 0.5, 1.0];
    assert_eq!(project_hessian(h, 1e-3), h);
    let p = project_hessian([1.0, 2.0, 1.0], 1e-3);
    let (l1, l2) = eig(p);
    assert!(
        (l1 - 3.0).abs() < 1e-14 && (l2 - 1e-3).abs() < 1e-14,
        "{p:?}"
    );
    // the eigenvector of 3 is (1, 1) / sqrt 2: p (1, 1) = 3 (1, 1)
    assert!((p[0] + p[1] - 3.0).abs() < 1e-14 && (p[1] + p[2] - 3.0).abs() < 1e-14);
    assert_eq!(project_hessian([0.0; 3], 0.5), [0.5, 0.0, 0.5]);
}

const Q: [f64; 5] = [2.0, 0.3, 1.5, 0.25, -0.5];

fn quad(x: [f64; 2]) -> f64 {
    let [a, c, b, d, e] = Q;
    0.5 * a * x[0] * x[0] + c * x[0] * x[1] + 0.5 * b * x[1] * x[1] + d * x[0] + e * x[1]
}

fn quad_det() -> f64 {
    Q[0] * Q[2] - Q[1] * Q[1]
}

fn grid(n: u64) -> Grid<2> {
    Grid::<2>::cube(n, -1.0, 1.0, Boundary::Dirichlet).unwrap()
}

#[test]
fn residual_vanishes_on_quadratics() {
    let g = grid(15);
    let mut p =
        MongeAmpere9::serial(g.clone(), FnRhs(|_| quad_det()), FnData(|x, _| quad(x))).unwrap();
    let v: Vec<f64> = p.coords().iter().map(|&x| quad(x)).collect();
    let mut f = vec![0.0; v.len()];
    p.residual(&v, &mut f).unwrap();
    let e = f.iter().fold(0.0f64, |m, x| m.max(x.abs()));
    assert!(e <= 1e-11, "residual {e:e}");
    // with a background: u_0 = |x|^2, v = u - u_0
    let mut p = MongeAmpere9::serial(g, FnRhs(|_| quad_det()), FnData(|x, _| quad(x)))
        .unwrap()
        .with_background(|x| x[0] * x[0] + x[1] * x[1]);
    let v: Vec<f64> = p
        .coords()
        .iter()
        .map(|&x| quad(x) - (x[0] * x[0] + x[1] * x[1]))
        .collect();
    p.residual(&v, &mut f).unwrap();
    let e = f.iter().fold(0.0f64, |m, x| m.max(x.abs()));
    assert!(e <= 1e-11, "residual with background {e:e}");
}

/// `f = g(x) + 0.3 u + 0.1 u_x^2`.
struct Mixed;
impl MaRhs<2> for Mixed {
    fn f(&self, x: [f64; 2], u: f64, p: [f64; 2], _t: f64) -> f64 {
        1.0 + x[0] * x[0] + 0.3 * u + 0.1 * p[0] * p[0]
    }
    fn df_du(&self, _x: [f64; 2], _u: f64, _p: [f64; 2], _t: f64) -> f64 {
        0.3
    }
    fn df_dp(&self, _x: [f64; 2], _u: f64, p: [f64; 2], _t: f64) -> [f64; 2] {
        [0.2 * p[0], 0.0]
    }
}

#[test]
fn jacobian_against_finite_differences() {
    let g = grid(23);
    let mut p = MongeAmpere9::serial(
        g,
        Mixed,
        FnData(|x: [f64; 2], _| (0.5 * (x[0] * x[0] + x[1] * x[1])).exp()),
    )
    .unwrap();
    let n = p.coords().len();
    let u: Vec<f64> = p
        .coords()
        .iter()
        .map(|&x| (0.5 * (x[0] * x[0] + x[1] * x[1])).exp() + 0.01 * (3.0 * x[0]).sin())
        .collect();
    let w: Vec<f64> = (0..n)
        .map(|i| ((i * 7919) % 13) as f64 / 6.0 - 1.0)
        .collect();
    p.linearize(&u).unwrap();
    let mut jw = vec![0.0; n];
    p.apply_jacobian(&w, &mut jw).unwrap();
    let del = 1e-5;
    let up: Vec<f64> = u.iter().zip(&w).map(|(a, b)| a + del * b).collect();
    let um: Vec<f64> = u.iter().zip(&w).map(|(a, b)| a - del * b).collect();
    let (mut fp, mut fm) = (vec![0.0; n], vec![0.0; n]);
    p.residual(&up, &mut fp).unwrap();
    p.residual(&um, &mut fm).unwrap();
    let scale = jw.iter().fold(0.0f64, |m, x| m.max(x.abs()));
    let e = (0..n).fold(0.0f64, |m, k| {
        m.max(((fp[k] - fm[k]) / (2.0 * del) - jw[k]).abs())
    });
    assert!(
        e <= 1e-7 * scale,
        "J w vs finite difference {e:e} (scale {scale:e})"
    );
    let mut d = vec![0.0; n];
    p.jacobian_diagonal(&mut d).unwrap();
    assert!(d.iter().all(|&x| x > 0.0));
}

#[test]
fn initial_guess_is_exact_for_radial_quadratics() {
    let a = 1.7;
    let u = move |x: [f64; 2]| 0.5 * a * (x[0] * x[0] + x[1] * x[1]);
    let p =
        MongeAmpere9::serial(grid(31), FnRhs(move |_| a * a), FnData(move |x, _| u(x))).unwrap();
    let mut v = vec![0.0; p.coords().len()];
    p.initial_guess(
        &mut SerialComm,
        &mut v,
        &GmgOpts::default(),
        &LinearOpts::new(1e-13, 200),
    )
    .unwrap();
    let e = p
        .coords()
        .iter()
        .zip(&v)
        .fold(0.0f64, |m, (&x, v)| m.max((u(x) - v).abs()));
    assert!(e <= 1e-10, "initial guess error {e:e}");
}

#[test]
fn newton_gmg_solves_a_quadratic_case() {
    let mut p =
        MongeAmpere9::serial(grid(31), FnRhs(|_| quad_det()), FnData(|x, _| quad(x))).unwrap();
    let mut v = vec![0.0; p.coords().len()];
    p.initial_guess(
        &mut SerialComm,
        &mut v,
        &GmgOpts::default(),
        &LinearOpts::new(1e-12, 200),
    )
    .unwrap();
    let go = GmgOpts::default();
    let o = newton_krylov(
        &mut p,
        &mut SerialComm,
        &mut v,
        &NewtonOpts::new(1e-12, 20).with_inner(LinearOpts::new(1e-4, 200).with_restart(30)),
        |p: &mut MongeAmpere9<_, _>| {
            p.gmg(&go, MgOpts::default())
                .map_err(|_| SolverError::InvalidInput("gmg"))
        },
        None,
        |_, _, _| Ok(()),
    )
    .unwrap();
    let e = p
        .coords()
        .iter()
        .zip(&v)
        .fold(0.0f64, |m, (&x, v)| m.max((quad(x) - v).abs()));
    println!(
        "quadratic case: {} Newton iterations, inner {:?}, error {e:e}",
        o.result.iters, o.stats.counts.inner_iters
    );
    assert!(o.result.iters <= 8, "{} Newton iterations", o.result.iters);
    assert!(e <= 1e-9, "error {e:e}");
}
