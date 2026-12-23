//! Non-homogeneous Dirichlet data through the affine split (DC-6), serial, and the per-point `Variable` stencil.
//!
//! - Manufactured Poisson `-Δu = f` on `[0, 1]^2` with `u = exp(x + y/2) + sin(2x) cos(y)` (nonzero boundary data):
//!   the discrete solution of `-A u = f + b_g` (`A` the linear part, `b_g` the boundary contribution) converges at
//!   order `2 +- 0.2` with FD2 (the margin allows the pre-asymptotic `h^4` term), and between 3.8 and 5.2 with FD4
//!   and `GhostRule::Extrapolate` on n = 15, 31, 63: the extrapolated ghost adds an `h^5` term with a large
//!   coefficient, so the observed orders on these grids are above 4 (4.83 and 4.91) and approach 4 from above under
//!   further refinement. The inner solves to 1e-13 relative are far below the errors (the smallest about 3e-9). FD4 with the default odd reflection stays below order 3 (it is second order
//!   at the boundary for general data), which is why the extrapolating rule exists.
//! - `Variable` with the weights of a `Taps` stencil gives the same bits as the `Taps` operator (apply, block apply
//!   and diagonal), a variable-coefficient `Variable` applies its weights point by point, and a `Variable` built
//!   for another layout is refused.

use lamellar_pde::bc::{FnData, Homogeneous};
use lamellar_pde::grid::{Boundary, Grid, GridLayout, field};
use lamellar_pde::stencil::{FdOrder, GhostRule, Laplacian, StencilOperator, Taps, Variable};
use lamellar_solvers::comm::SerialComm;
use lamellar_solvers::linear::{Jacobi, LinearOperator, LinearOpts, LinearSolver, Method, Shifted};

fn exact(x: [f64; 2]) -> f64 {
    (x[0] + 0.5 * x[1]).exp() + (2.0 * x[0]).sin() * x[1].cos()
}
fn source(x: [f64; 2]) -> f64 {
    // -Δu
    -1.25 * (x[0] + 0.5 * x[1]).exp() + 5.0 * (2.0 * x[0]).sin() * x[1].cos()
}

/// The max-norm error of the discrete solution on an n x n grid.
fn solve(n: u64, order: FdOrder, rule: GhostRule) -> f64 {
    let g = Grid::<2>::cube(n, 0.0, 1.0, Boundary::Dirichlet).unwrap();
    let data = FnData(|x: [f64; 2], _t: f64| exact(x));
    let mut op = StencilOperator::serial(g.clone(), Laplacian::new(&g, order), data)
        .unwrap()
        .with_ghost_rule(rule)
        .unwrap();
    let lay = GridLayout::serial(&g).unwrap();
    let nl = lay.local_len();
    let mut rhs = vec![0.0; nl];
    field::fill(&lay, &mut rhs, source).unwrap();
    let mut bg = vec![0.0; nl];
    op.affine(0.0, &mut bg).unwrap();
    rhs.iter_mut().zip(&bg).for_each(|(r, b)| *r += *b);
    let method = if rule == GhostRule::Reflect {
        Method::Cg
    } else {
        Method::Gmres
    };
    let mut a = Shifted::new(&mut op, -1.0, 0.0);
    let mut m = Jacobi::new(&a).unwrap();
    let mut u = vec![0.0; nl];
    let out = LinearSolver::new(method, LinearOpts::new(1e-13, 20000).with_restart(80))
        .unwrap()
        .solve(&mut a, &mut m, &mut SerialComm, &rhs, &mut u)
        .unwrap();
    assert!(out.result.rel_res <= 1e-13, "{n}: {:?}", out.result);
    let mut ex = vec![0.0; nl];
    field::fill(&lay, &mut ex, exact).unwrap();
    u.iter()
        .zip(&ex)
        .map(|(a, b)| (a - b).abs())
        .fold(0.0, f64::max)
}

fn orders(e: &[f64]) -> Vec<f64> {
    // h = 1/(n+1) halves from n = 15 to 31 to 63
    e.windows(2).map(|w| (w[0] / w[1]).log2()).collect()
}

#[test]
fn manufactured_poisson_with_boundary_data() {
    let ns = [15, 31, 63];
    let e2: Vec<f64> = ns
        .iter()
        .map(|&n| solve(n, FdOrder::Fd2, GhostRule::Reflect))
        .collect();
    for o in orders(&e2) {
        assert!((1.8..=2.2).contains(&o), "FD2: order {o} from {e2:?}");
    }
    let e4: Vec<f64> = ns
        .iter()
        .map(|&n| solve(n, FdOrder::Fd4, GhostRule::Extrapolate))
        .collect();
    // at least fourth order; above 4 on these grids: the boundary closure's h^5 term has a large coefficient
    // (observed orders 4.83 and 4.91, errors 2.3e-6, 8.1e-8, 2.7e-9), so the upper bound is the next order plus
    // the FD2 margin
    for o in orders(&e4) {
        assert!(
            (3.8..=5.2).contains(&o),
            "FD4 extrapolate: order {o} from {e4:?}"
        );
    }
    assert!(e4[2] < e2[2] / 100.0, "FD4 {e4:?} vs FD2 {e2:?}");
    let er: Vec<f64> = ns
        .iter()
        .map(|&n| solve(n, FdOrder::Fd4, GhostRule::Reflect))
        .collect();
    let last = orders(&er)[1];
    assert!(last < 3.0, "FD4 reflect: order {last} from {er:?}");
}

/// Extrapolation needs a width-2 stencil's boxes to have 4 points across a Dirichlet edge, and refuses wider stencils.
#[test]
fn extrapolate_checks() {
    let g = Grid::<1>::cube(3, 0.0, 1.0, Boundary::Dirichlet).unwrap();
    let op = StencilOperator::<f64, _, _, 1>::serial(g.clone(), Laplacian::fd4(&g), Homogeneous)
        .unwrap();
    assert!(op.with_ghost_rule(GhostRule::Extrapolate).is_err());
    let g = Grid::<1>::cube(8, 0.0, 1.0, Boundary::Dirichlet).unwrap();
    let wide = Taps::<f64, 1>::new(vec![([-3], 1.0), ([0], -2.0), ([3], 1.0)]);
    let op = StencilOperator::serial(g, wide, Homogeneous).unwrap();
    assert!(op.with_ghost_rule(GhostRule::Extrapolate).is_err());
}

#[test]
fn variable_matches_taps_and_applies_its_weights() {
    let g = Grid::<2>::new(
        [9, 7],
        [0.0; 2],
        [1.0; 2],
        [Boundary::Dirichlet, Boundary::Periodic],
    )
    .unwrap();
    let lay = GridLayout::serial(&g).unwrap();
    let taps = vec![
        ([-1, 0], 1.5),
        ([0, -1], -0.25),
        ([0, 0], 3.0),
        ([0, 1], 0.75),
        ([1, 0], -2.0),
        ([2, 0], 0.125),
    ];
    let offs: Vec<[i8; 2]> = taps.iter().map(|(o, _)| *o).collect();
    let ws: Vec<f64> = taps.iter().map(|(_, w)| *w).collect();
    let mut t = StencilOperator::serial(g.clone(), Taps::new(taps.clone()), Homogeneous).unwrap();
    let var = Variable::new(&lay, offs.clone(), |_, k| ws[k]);
    // a Variable built for another layout (one more point in x) is refused
    let g2 = Grid::<2>::new(
        [10, 7],
        [0.0; 2],
        [1.0; 2],
        [Boundary::Dirichlet, Boundary::Periodic],
    )
    .unwrap();
    let other = Variable::new(&GridLayout::serial(&g2).unwrap(), offs.clone(), |_, k| {
        ws[k]
    });
    assert!(StencilOperator::serial(g.clone(), other, Homogeneous).is_err());
    let mut v = StencilOperator::serial(g.clone(), var, Homogeneous).unwrap();
    let nl = lay.local_len();
    let x: Vec<f64> = (0..nl)
        .map(|i| ((i * 37 % 11) as f64 - 5.0) / 3.0)
        .collect();
    let (mut y1, mut y2) = (vec![0.0; nl], vec![0.0; nl]);
    t.apply(&x, &mut y1).unwrap();
    v.apply(&x, &mut y2).unwrap();
    assert!(y1.iter().zip(&y2).all(|(a, b)| a.to_bits() == b.to_bits()));
    let x2: Vec<f64> = x.iter().flat_map(|&a| [a, -0.5 * a]).collect();
    let (mut b1, mut b2) = (vec![0.0; 2 * nl], vec![0.0; 2 * nl]);
    t.apply_block(2, &x2, &mut b1).unwrap();
    v.apply_block(2, &x2, &mut b2).unwrap();
    assert!(b1.iter().zip(&b2).all(|(a, b)| a.to_bits() == b.to_bits()));
    let (mut d1, mut d2) = (vec![0.0; nl], vec![0.0; nl]);
    t.diagonal(&mut d1).unwrap();
    v.diagonal(&mut d2).unwrap();
    assert!(d1.iter().zip(&d2).all(|(a, b)| a.to_bits() == b.to_bits()));
    // a centre weight depending on the point: y = c(i) x on the identity offset
    let cw = |i: [u64; 2]| 1.0 + (i[0] * 10 + i[1]) as f64;
    let mut c = StencilOperator::serial(
        g.clone(),
        Variable::new(&lay, vec![[0, 0]], |i, _| cw(i)),
        Homogeneous,
    )
    .unwrap();
    let mut y = vec![0.0; nl];
    c.apply(&x, &mut y).unwrap();
    for k in 0..nl {
        let i = lay.local_to_grid(k);
        assert_eq!(y[k], x[k] * cw(i));
    }
}
