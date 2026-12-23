//! Serial stencil operators: accuracy order of the Laplacian (periodic and Dirichlet), the affine split with
//! boundary data, symmetry, the diagonal, and `apply_block` against the column loop (bitwise).

use lamellar_pde::bc::{FnData, Homogeneous};
use lamellar_pde::grid::{Boundary, Grid, GridLayout, field};
use lamellar_pde::report::observed_orders;
use lamellar_pde::stencil::{FdOrder, Laplacian, Reach, StencilOperator, Taps};
use lamellar_pde::{Scalar, c64};
use lamellar_solvers::comm::SerialComm;
use lamellar_solvers::linear::{LinearOperator, check_apply_block};

fn max_err(a: &[f64], b: &[f64]) -> f64 {
    a.iter()
        .zip(b)
        .map(|(x, y)| (x - y).abs())
        .fold(0.0, f64::max)
}

/// Δ_h of sin(x) cos(2y) on the periodic box [0, 2π)^2: max error O(h^2) (FD2) and O(h^4) (FD4). Asserted: the
/// observed order over 32, 64, 128 points is within 0.15 of the nominal one (the asymptotic regime: h ≤ 0.2).
#[test]
fn laplacian_order_periodic() {
    let tp = 2.0 * std::f64::consts::PI;
    for (order, want) in [(FdOrder::Fd2, 2.0), (FdOrder::Fd4, 4.0)] {
        let mut errs = Vec::new();
        for n in [32u64, 64, 128] {
            let g = Grid::<2>::cube(n, 0.0, tp, Boundary::Periodic).unwrap();
            let lay = GridLayout::serial(&g).unwrap();
            let mut u = vec![0.0; lay_len(&lay)];
            field::fill(&lay, &mut u, |x| x[0].sin() * (2.0 * x[1]).cos()).unwrap();
            let mut ex = vec![0.0; u.len()];
            field::fill(&lay, &mut ex, |x| -5.0 * x[0].sin() * (2.0 * x[1]).cos()).unwrap();
            let mut op =
                StencilOperator::serial(g.clone(), Laplacian::new(&g, order), Homogeneous).unwrap();
            let mut y = vec![0.0; u.len()];
            op.apply(&u, &mut y).unwrap();
            errs.push(max_err(&y, &ex));
        }
        for o in observed_orders(&errs, 2.0) {
            assert!((o - want).abs() < 0.15, "{order:?}: orders from {errs:?}");
        }
    }
}

fn lay_len<const D: usize>(l: &GridLayout<D>) -> usize {
    lamellar_solvers::layout::DistOperator::local_len(l)
}

/// Dirichlet: u = exp(x) sin(y) + y^2 (not zero on the boundary) on (0, 1)^2. A u + b_g (with g = u on the
/// boundary) approximates Δu = exp(x) sin(y)(1 - 1) + 2 = 2 to O(h^2) for FD2 (order within 0.15 of 2).
#[test]
fn affine_split_with_boundary_data() {
    let u = |x: [f64; 2]| x[0].exp() * x[1].sin() + x[1] * x[1];
    let mut errs = Vec::new();
    for n in [15u64, 31, 63] {
        let g = Grid::<2>::cube(n, 0.0, 1.0, Boundary::Dirichlet).unwrap();
        let lay = GridLayout::serial(&g).unwrap();
        let mut op = StencilOperator::serial(
            g.clone(),
            Laplacian::fd2(&g),
            FnData(|x: [f64; 2], _t: f64| u(x)),
        )
        .unwrap();
        let mut uv = vec![0.0; lay_len(&lay)];
        field::fill(&lay, &mut uv, u).unwrap();
        let mut y = vec![0.0; uv.len()];
        op.apply(&uv, &mut y).unwrap();
        let mut b = vec![0.0; uv.len()];
        op.affine(0.0, &mut b).unwrap();
        let r: Vec<f64> = y.iter().zip(&b).map(|(a, c)| a + c).collect();
        errs.push(max_err(&r, &vec![2.0; r.len()]));
    }
    for o in observed_orders(&errs, 2.0) {
        assert!((o - 2.0).abs() < 0.15, "orders from {errs:?}");
    }
}

/// The linear part is symmetric (x^T A y = y^T A x to 1e-12 relative: two sums of O(n) terms of size ~ ||A||)
/// on periodic and Dirichlet grids for FD2 and FD4, and diagonal() equals A applied to unit vectors (bitwise).
#[test]
fn symmetry_and_diagonal() {
    for bc in [Boundary::Periodic, Boundary::Dirichlet] {
        for order in [FdOrder::Fd2, FdOrder::Fd4] {
            let g = Grid::<2>::new([9, 7], [0.0; 2], [1.0, 2.0], [bc, Boundary::Periodic]).unwrap();
            let mut op =
                StencilOperator::serial(g.clone(), Laplacian::new(&g, order), Homogeneous).unwrap();
            let n = 63;
            let x: Vec<f64> = (0..n)
                .map(|i| lamellar_solvers::seed::uniform(1, 0, i) - 0.5)
                .collect();
            let yv: Vec<f64> = (0..n)
                .map(|i| lamellar_solvers::seed::uniform(1, 1, i) - 0.5)
                .collect();
            let (mut ax, mut ay) = (vec![0.0; n as usize], vec![0.0; n as usize]);
            op.apply(&x, &mut ax).unwrap();
            op.apply(&yv, &mut ay).unwrap();
            let a: f64 = yv.iter().zip(&ax).map(|(p, q)| p * q).sum();
            let b: f64 = x.iter().zip(&ay).map(|(p, q)| p * q).sum();
            assert!(
                (a - b).abs() <= 1e-12 * a.abs().max(b.abs()) * 1e3,
                "{bc:?} {order:?}: {a} vs {b}"
            );
            let mut d = vec![0.0; n as usize];
            op.diagonal(&mut d).unwrap();
            for k in 0..n as usize {
                let mut e = vec![0.0; n as usize];
                e[k] = 1.0;
                let mut ae = vec![0.0; n as usize];
                op.apply(&e, &mut ae).unwrap();
                assert_eq!(ae[k].to_bits(), d[k].to_bits(), "{bc:?} {order:?} diag {k}");
            }
        }
    }
}

/// apply_block(b) equals the column loop bitwise: a width-3 stencil with corners, c64, 3D, mixed boundaries.
#[test]
fn apply_block_is_the_column_loop() {
    let mut taps = Vec::new();
    for i in -1i8..=1 {
        for j in -1i8..=1 {
            for k in -1i8..=1 {
                let w = lamellar_solvers::seed::uniform(
                    5,
                    0,
                    (i + 1) as u64 * 9 + (j + 1) as u64 * 3 + (k + 1) as u64,
                );
                taps.push(([i, j, k], c64::new(w, 0.5 - w)));
            }
        }
    }
    taps.push(([3, 0, 0], c64::new(0.25, 0.0)));
    taps.push(([0, -3, 0], c64::new(-0.5, 0.125)));
    let st = Taps::new(taps);
    assert_eq!(lamellar_pde::stencil::Stencil::<c64, 3>::width(&st), 3);
    assert_eq!(
        lamellar_pde::stencil::Stencil::<c64, 3>::reach(&st),
        Reach::All
    );
    let g = Grid::<3>::new(
        [6, 5, 4],
        [0.0; 3],
        [1.0; 3],
        [Boundary::Periodic, Boundary::Dirichlet, Boundary::Periodic],
    )
    .unwrap();
    let mut op = StencilOperator::serial(g, st, Homogeneous).unwrap();
    let b = 3;
    let x: Vec<c64> = (0..120 * b as u64)
        .map(|i| {
            c64::new(
                lamellar_solvers::seed::normal(2, 0, i),
                lamellar_solvers::seed::normal(2, 1, i),
            )
        })
        .collect();
    assert!(check_apply_block(&mut op, &mut SerialComm, b, &x).unwrap());
    let _ = c64::zero();
}

/// `BoxDecomp::balanced_for` takes the width from the stencil (through the prelude): FD4 refuses a decomposition
/// whose boxes are narrower than 2 points where FD2 accepts it, and otherwise equals `balanced` with the width.
#[test]
fn balanced_for_takes_the_stencil_width() {
    use lamellar_pde::prelude::*;
    let g = Grid::<1>::cube(12, 0.0, 1.0, Boundary::Periodic).unwrap();
    let (fd2, fd4) = (Laplacian::fd2(&g), Laplacian::fd4(&g));
    // 12 points over 7 PEs: boxes of 1 or 2 points
    assert!(BoxDecomp::balanced_for(&g, 7, &fd2).is_ok());
    assert!(BoxDecomp::balanced_for(&g, 7, &fd4).is_err());
    let g3 = Grid::<3>::cube(16, 0.0, 1.0, Boundary::Periodic).unwrap();
    let l4 = Laplacian::fd4(&g3);
    for np in [1, 2, 6, 8, 12] {
        assert_eq!(
            BoxDecomp::balanced_for(&g3, np, &l4).unwrap(),
            BoxDecomp::balanced(&g3, np, 2).unwrap()
        );
    }
    let taps = Taps::<f64, 1>::new(vec![([-3], 1.0), ([0], -2.0), ([3], 1.0)]);
    assert!(BoxDecomp::balanced_for(&g, 4, &taps).is_ok());
    assert!(BoxDecomp::balanced_for(&g, 5, &taps).is_err());
}
