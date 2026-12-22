//! `StencilOperator::local_block` (serial: the block is the whole operator) and `BlockIlu0` on it.
//!
//! - FD2 and FD4 Laplacians (Dirichlet; Dirichlet x periodic; FD4 with `GhostRule::Extrapolate`) and a nonsymmetric
//!   width-2 `Taps` stencil: `block x` equals `A x` to 1e-13 relative, and the block's diagonal equals
//!   `LinearOperator::diagonal` bitwise.
//! - GMRES(30) on `-Δ_h` (FD2, 63^2) to 1e-10 with `BlockIlu0` takes fewer iterations than with Jacobi.

use lamellar_pde::bc::Homogeneous;
use lamellar_pde::grid::{Boundary, Grid};
use lamellar_pde::stencil::{FdOrder, GhostRule, Laplacian, Stencil, StencilOperator, Taps};
use lamellar_solvers::comm::SerialComm;
use lamellar_solvers::linear::{BlockIlu0, Jacobi, LinearOperator, LinearOpts, Shifted, gmres};
use lamellar_solvers::sparse::CsrMatrix;

fn spmv(m: &CsrMatrix<f64>, x: &[f64]) -> Vec<f64> {
    (0..m.nrows)
        .map(|i| {
            let (c, v) = m.row(i);
            c.iter().zip(v).map(|(&c, &v)| v * x[c as usize]).sum()
        })
        .collect()
}

fn check<St: Stencil<f64, 2>>(mut op: StencilOperator<f64, St, Homogeneous, 2>, what: &str) {
    let n = op.local_len();
    let blk = op.local_block();
    assert_eq!(blk.nrows, n);
    let x: Vec<f64> = (0..n)
        .map(|i| ((i * 7919) % 23) as f64 / 7.0 - 1.5)
        .collect();
    let mut ax = vec![0.0; n];
    op.apply(&x, &mut ax).unwrap();
    let bx = spmv(&blk, &x);
    let scale = ax.iter().fold(0.0f64, |m, v| m.max(v.abs()));
    let e = ax
        .iter()
        .zip(&bx)
        .fold(0.0f64, |m, (a, b)| m.max((a - b).abs()));
    assert!(
        e <= 1e-13 * scale,
        "{what}: block x vs A x {e:e} (scale {scale:e})"
    );
    let mut d = vec![0.0; n];
    op.diagonal(&mut d).unwrap();
    for (i, di) in d.iter().enumerate() {
        let (c, v) = blk.row(i);
        let k = c.iter().position(|&c| c as usize == i).expect("diagonal");
        assert_eq!(v[k].to_bits(), di.to_bits(), "{what}: diagonal at {i}");
    }
}

use lamellar_solvers::layout::DistOperator;

#[test]
fn block_equals_the_operator() {
    let gd = Grid::<2>::new([12, 9], [0.0; 2], [1.0; 2], [Boundary::Dirichlet; 2]).unwrap();
    let gm = Grid::<2>::new(
        [12, 9],
        [0.0; 2],
        [1.0; 2],
        [Boundary::Dirichlet, Boundary::Periodic],
    )
    .unwrap();
    for g in [&gd, &gm] {
        for order in [FdOrder::Fd2, FdOrder::Fd4] {
            check(
                StencilOperator::serial(g.clone(), Laplacian::new(g, order), Homogeneous).unwrap(),
                &format!("{order:?} {:?}", g.bc),
            );
        }
        check(
            StencilOperator::serial(g.clone(), Laplacian::fd4(g), Homogeneous)
                .unwrap()
                .with_ghost_rule(GhostRule::Extrapolate)
                .unwrap(),
            &format!("Fd4 extrapolate {:?}", g.bc),
        );
        let taps = Taps::new(vec![
            ([-1, 0], 1.5),
            ([0, -1], -0.25),
            ([0, 0], 3.0),
            ([0, 1], 0.75),
            ([1, 0], -2.0),
            ([2, 0], 0.125),
            ([1, 1], 0.5),
        ]);
        check(
            StencilOperator::serial(g.clone(), taps, Homogeneous).unwrap(),
            &format!("taps {:?}", g.bc),
        );
    }
}

#[test]
fn block_ilu0_against_jacobi() {
    let g = Grid::<2>::cube(63, 0.0, 1.0, Boundary::Dirichlet).unwrap();
    let lap = StencilOperator::serial(g.clone(), Laplacian::fd2(&g), Homogeneous).unwrap();
    let blk = lap.local_block();
    let mut a = Shifted::new(lap, -1.0, 0.0);
    let neg = CsrMatrix {
        vals: blk.vals.iter().map(|v| -v).collect(),
        ..blk
    };
    let mut ilu = BlockIlu0::new(&a, &neg).unwrap();
    let mut jac = Jacobi::new(&a).unwrap();
    let n = a.local_len();
    let b: Vec<f64> = (0..n).map(|i| ((i * 7919) % 17) as f64 - 8.0).collect();
    let opts = LinearOpts::new(1e-10, 5000).with_restart(30);
    let mut x = vec![0.0; n];
    let oi = gmres(&mut a, &mut ilu, &mut SerialComm, &b, &mut x, &opts).unwrap();
    let mut x = vec![0.0; n];
    let oj = gmres(&mut a, &mut jac, &mut SerialComm, &b, &mut x, &opts).unwrap();
    let (ii, ij) = (oi.stats.counts.iters, oj.stats.counts.iters);
    println!("GMRES(30) on -Δ_h 63^2: BlockIlu0 {ii}, Jacobi {ij}");
    assert!(ii < ij, "BlockIlu0 {ii} vs Jacobi {ij}");
}
