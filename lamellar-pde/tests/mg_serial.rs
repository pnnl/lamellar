//! Geometric multigrid (serial): Poisson `-Δ_h u = f` (FD2, zero Dirichlet data) on `[0, 1]^D` with the
//! rediscretized hierarchy of `mg::serial_hierarchy` down to 3 points per dimension.
//!
//! - V(2,2) with red-black Gauss-Seidel contracts the residual by a factor `< 0.2` per cycle in 2D (n = 31, 63, 127)
//!   and 3D (n = 15, 31), flat in `h` (within 0.05);
//! - PCG with the damped-Jacobi cycle (declared HPD) converges to `rtol = 1e-10` in at most 12 iterations at every
//!   size (the levels declared SPD with `GmgOpts::spd`);
//! - the Chebyshev smoother (degree 2, Lanczos bounds) gives a V(2,2) factor `< 0.2`, flat in `h`, and its HPD
//!   cycle preconditions CG to `rtol = 1e-10` in at most 12 iterations;
//! - `coarsen`: n -> (n - 1) / 2, the coarse boxes follow the fine ones; even n, periodic or too-small grids stop.

use lamellar_pde::bc::Homogeneous;
use lamellar_pde::grid::{Boundary, BoxDecomp, Grid};
use lamellar_pde::mg::{Chebyshev, GmgOpts, LevelOp, Smoother, coarsen, serial_hierarchy};
use lamellar_pde::stencil::{Laplacian, StencilOperator};
use lamellar_solvers::comm::SerialComm;
use lamellar_solvers::linear::mg::{MgOpts, Multigrid};
use lamellar_solvers::linear::{LinearOperator, LinearOpts, Preconditioner, Shifted, cg};

fn minus_lap<const D: usize>(
    g: &Grid<D>,
) -> Shifted<f64, StencilOperator<f64, Laplacian<D>, Homogeneous, D>> {
    let lap = StencilOperator::serial(g.clone(), Laplacian::fd2(g), Homogeneous).unwrap();
    Shifted::new(lap, -1.0, 0.0)
}

fn build<const D: usize>(
    g: &Grid<D>,
    _: &lamellar_pde::grid::GridLayout<D>,
) -> Result<LevelOp, lamellar_pde::error::PdeLocalError> {
    Ok(Box::new(minus_lap(g)))
}

fn rhs(n: usize) -> Vec<f64> {
    (0..n).map(|i| ((i * 7919) % 17) as f64 - 8.0).collect()
}

fn norm(x: &[f64]) -> f64 {
    x.iter().map(|v| v * v).sum::<f64>().sqrt()
}

fn factor<const D: usize>(n: u64, smoother: Smoother) -> f64 {
    let g = Grid::<D>::cube(n, 0.0, 1.0, Boundary::Dirichlet).unwrap();
    let h = serial_hierarchy(&g, &GmgOpts::default().with_smoother(smoother), build::<D>).unwrap();
    let mut mg = Multigrid::new(h, MgOpts::default()).unwrap();
    let mut a = minus_lap(&g);
    let len = g.len() as usize;
    let b = rhs(len);
    let (mut x, mut r, mut z) = (vec![0.0; len], b.clone(), vec![0.0; len]);
    let r0 = norm(&r);
    let cycles = 6;
    for _ in 0..cycles {
        mg.apply_inv(&r, &mut z).unwrap();
        x.iter_mut().zip(&z).for_each(|(a, b)| *a += b);
        a.apply(&x, &mut r).unwrap();
        r.iter_mut().zip(&b).for_each(|(r, b)| *r = b - *r);
    }
    (norm(&r) / r0).powf(1.0 / cycles as f64)
}

fn flat(f: &[f64]) {
    let (lo, hi) = f
        .iter()
        .fold((f64::MAX, 0.0f64), |(l, h), &v| (l.min(v), h.max(v)));
    assert!(hi < 0.2 && hi - lo <= 0.05, "factors {f:?}");
}

#[test]
fn red_black_v_cycle_factor_2d_3d() {
    flat(&[31, 63, 127].map(|n| factor::<2>(n, Smoother::RedBlack)));
    flat(&[15, 31].map(|n| factor::<3>(n, Smoother::RedBlack)));
}

#[test]
fn pcg_with_jacobi_cycle_is_flat_in_h() {
    for n in [31u64, 63, 127] {
        let g = Grid::<2>::cube(n, 0.0, 1.0, Boundary::Dirichlet).unwrap();
        let h = serial_hierarchy(&g, &GmgOpts::default().with_spd(true), build::<2>).unwrap();
        let mut mg = Multigrid::new(h, MgOpts::default().with_hpd(true)).unwrap();
        let mut a = minus_lap(&g);
        let b = rhs(g.len() as usize);
        let mut x = vec![0.0; b.len()];
        let o = cg(
            &mut a,
            &mut mg,
            &mut SerialComm,
            &b,
            &mut x,
            &LinearOpts::new(1e-10, 100),
        )
        .unwrap();
        assert!(
            o.stats.counts.iters <= 12,
            "n = {n}: {} iterations",
            o.stats.counts.iters
        );
    }
}

#[test]
fn chebyshev_v_cycle_factor_and_pcg() {
    let c = Smoother::Chebyshev(Chebyshev::default());
    let f2 = [31, 63, 127].map(|n| factor::<2>(n, c));
    let f3 = [15, 31].map(|n| factor::<3>(n, c));
    eprintln!("chebyshev V(2,2) factors 2d {f2:?} 3d {f3:?}");
    flat(&f2);
    flat(&f3);
    for n in [31u64, 63, 127] {
        let g = Grid::<2>::cube(n, 0.0, 1.0, Boundary::Dirichlet).unwrap();
        let opts = GmgOpts::default().with_spd(true).with_smoother(c);
        let h = serial_hierarchy(&g, &opts, build::<2>).unwrap();
        let mut mg = Multigrid::new(h, MgOpts::default().with_hpd(true)).unwrap();
        let mut a = minus_lap(&g);
        let b = rhs(g.len() as usize);
        let mut x = vec![0.0; b.len()];
        let o = cg(
            &mut a,
            &mut mg,
            &mut SerialComm,
            &b,
            &mut x,
            &LinearOpts::new(1e-10, 100),
        )
        .unwrap();
        assert!(
            o.stats.counts.iters <= 12,
            "n = {n}: {} iterations",
            o.stats.counts.iters
        );
    }
}

#[test]
fn coarsening_rules() {
    let g = Grid::<2>::cube(31, 0.0, 1.0, Boundary::Dirichlet).unwrap();
    let (c, dc) = coarsen(&g, &BoxDecomp::new([2, 3])).unwrap();
    assert_eq!(c.n, [15, 15]);
    // fine splits [0, 16, 31] and [0, 11, 21, 31] -> floor(s / 2)
    assert_eq!(dc.splits_on(&c), [vec![0, 8, 15], vec![0, 5, 10, 15]]);
    assert!(
        coarsen(
            &Grid::<2>::cube(30, 0.0, 1.0, Boundary::Dirichlet).unwrap(),
            &BoxDecomp::new([1, 1])
        )
        .is_none()
    );
    assert!(
        coarsen(
            &Grid::<2>::cube(31, 0.0, 1.0, Boundary::Periodic).unwrap(),
            &BoxDecomp::new([1, 1])
        )
        .is_none()
    );
    assert!(
        coarsen(
            &Grid::<1>::cube(1, 0.0, 1.0, Boundary::Dirichlet).unwrap(),
            &BoxDecomp::new([1])
        )
        .is_none()
    );
    // 7 points on 4 PEs: fine splits [0, 2, 4, 6, 7] -> [0, 1, 2, 3, 3]: an empty coarse box stops the coarsening
    assert!(
        coarsen(
            &Grid::<1>::cube(7, 0.0, 1.0, Boundary::Dirichlet).unwrap(),
            &BoxDecomp::new([4])
        )
        .is_none()
    );
}

/// `GmgOpts::coarse_direct`: a one-level hierarchy whose only level is solved directly is an exact solve (residual
/// at rounding), and a full hierarchy with the direct coarsest solve keeps the red-black factor below 0.2.
#[test]
fn direct_coarsest_solve() {
    let g = Grid::<3>::cube(7, 0.0, 1.0, Boundary::Dirichlet).unwrap();
    let opts = GmgOpts::default()
        .with_max_levels(1)
        .with_coarse_direct(512);
    let h = serial_hierarchy(&g, &opts, build::<3>).unwrap();
    let mut mg = Multigrid::new(h, MgOpts::default()).unwrap();
    let len = g.len() as usize;
    let b = rhs(len);
    let mut x = vec![0.0; len];
    mg.apply_inv(&b, &mut x).unwrap();
    let mut r = vec![0.0; len];
    minus_lap(&g).apply(&x, &mut r).unwrap();
    r.iter_mut().zip(&b).for_each(|(r, b)| *r = b - *r);
    assert!(norm(&r) <= 1e-12 * norm(&b), "direct residual {}", norm(&r));
    let g = Grid::<3>::cube(31, 0.0, 1.0, Boundary::Dirichlet).unwrap();
    let h = serial_hierarchy(&g, &GmgOpts::default().with_coarse_direct(512), build::<3>).unwrap();
    let mut mg = Multigrid::new(h, MgOpts::default()).unwrap();
    let len = g.len() as usize;
    let b = rhs(len);
    let (mut x, mut r, mut z) = (vec![0.0; len], b.clone(), vec![0.0; len]);
    for _ in 0..4 {
        mg.apply_inv(&r, &mut z).unwrap();
        x.iter_mut().zip(&z).for_each(|(a, b)| *a += b);
        minus_lap(&g).apply(&x, &mut r).unwrap();
        r.iter_mut().zip(&b).for_each(|(r, b)| *r = b - *r);
    }
    let f = (norm(&r) / norm(&b)).powf(0.25);
    assert!(f < 0.2, "factor {f}");
}
