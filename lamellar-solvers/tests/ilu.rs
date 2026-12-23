//! `BlockIlu0`, serial (one block):
//!
//! - exact on a tridiagonal matrix (ILU(0) of a tridiagonal matrix is its LU: `M^{-1} A x = x` to 1e-13 relative);
//! - on 2-D convection-diffusion (5-point upwind, 63^2, Péclet 50 per cell at most), GMRES(30) to 1e-10 with
//!   `BlockIlu0` takes at most half the iterations of Jacobi;
//! - ghost columns (indices `>= local_len`) are dropped: the factors equal those of the block without them;
//! - a missing diagonal, unsorted columns, a zero pivot and a wrong row count are refused (`InvalidInput`).

use lamellar_solvers::SolverError;
use lamellar_solvers::comm::SerialComm;
use lamellar_solvers::linear::{
    BlockIlu0, DistOperator, Jacobi, LinearOperator, LinearOpts, Preconditioner, gmres,
};
use lamellar_solvers::sparse::CsrMatrix;
use std::convert::Infallible;

struct Csr(CsrMatrix<f64>);
impl DistOperator for Csr {
    fn global_len(&self) -> u64 {
        self.0.nrows as u64
    }
    fn local_range(&self) -> std::ops::Range<u64> {
        0..self.0.nrows as u64
    }
}
impl LinearOperator<f64> for Csr {
    type Error = Infallible;
    fn apply(&mut self, x: &[f64], y: &mut [f64]) -> Result<(), Infallible> {
        for (i, yi) in y.iter_mut().enumerate() {
            let (c, v) = self.0.row(i);
            *yi = c.iter().zip(v).map(|(&c, &v)| v * x[c as usize]).sum();
        }
        Ok(())
    }
    fn diagonal(&self, d: &mut [f64]) -> Option<()> {
        for (i, di) in d.iter_mut().enumerate() {
            let (c, v) = self.0.row(i);
            *di = c
                .iter()
                .zip(v)
                .find(|(c, _)| **c as usize == i)
                .map(|(_, v)| *v)?;
        }
        Some(())
    }
}

/// CSR from sorted rows of `(col, value)`.
fn csr(n: usize, ncols: usize, rows: impl Fn(usize) -> Vec<(u32, f64)>) -> CsrMatrix<f64> {
    let mut m = CsrMatrix {
        nrows: n,
        ncols,
        indptr: vec![0],
        indices: vec![],
        vals: vec![],
    };
    for i in 0..n {
        for (c, v) in rows(i) {
            m.indices.push(c);
            m.vals.push(v);
        }
        m.indptr.push(m.indices.len() as u64);
    }
    m
}

fn tridiag(n: usize) -> CsrMatrix<f64> {
    csr(n, n, |i| {
        let mut r = vec![];
        if i > 0 {
            r.push((i as u32 - 1, -1.0 - 0.1 * (i % 3) as f64));
        }
        r.push((i as u32, 4.0 + (i % 5) as f64));
        if i + 1 < n {
            r.push((i as u32 + 1, -2.0));
        }
        r
    })
}

/// `-Δ u + b · ∇u` (upwind) on an `m x m` interior grid, spacing `1 / (m + 1)`, `b = (beta, beta / 2)`.
fn convdiff(m: usize, beta: f64) -> CsrMatrix<f64> {
    let h = 1.0 / (m as f64 + 1.0);
    let (bx, by) = (beta, beta / 2.0);
    csr(m * m, m * m, |k| {
        let (i, j) = (k / m, k % m);
        let d = 4.0 / (h * h) + (bx + by) / h;
        let mut r = vec![];
        if i > 0 {
            r.push(((k - m) as u32, -1.0 / (h * h) - by / h));
        }
        if j > 0 {
            r.push(((k - 1) as u32, -1.0 / (h * h) - bx / h));
        }
        r.push((k as u32, d));
        if j + 1 < m {
            r.push(((k + 1) as u32, -1.0 / (h * h)));
        }
        if i + 1 < m {
            r.push(((k + m) as u32, -1.0 / (h * h)));
        }
        r
    })
}

#[test]
fn exact_on_tridiagonal() {
    let n = 200;
    let mut a = Csr(tridiag(n));
    let mut m = BlockIlu0::new(&a, &a.0).unwrap();
    let x: Vec<f64> = (0..n).map(|i| ((i * 37) % 11) as f64 - 5.0).collect();
    let (mut ax, mut z) = (vec![0.0; n], vec![0.0; n]);
    a.apply(&x, &mut ax).unwrap();
    m.apply_inv(&ax, &mut z).unwrap();
    let e = z
        .iter()
        .zip(&x)
        .map(|(a, b)| (a - b).abs())
        .fold(0.0, f64::max);
    assert!(e <= 1e-13 * 5.0, "max error {e:e}");
    assert!(!m.is_hpd());
    assert!(m.is_fixed());
}

#[test]
fn gmres_iterations_against_jacobi() {
    let a0 = convdiff(63, 3200.0);
    let n = a0.nrows;
    let b: Vec<f64> = (0..n).map(|i| ((i * 7919) % 17) as f64 - 8.0).collect();
    let opts = LinearOpts::new(1e-10, 2000).with_restart(30);
    let mut a = Csr(a0);
    let mut ilu = BlockIlu0::new(&a, &a.0).unwrap();
    let mut jac = Jacobi::new(&a).unwrap();
    let mut x = vec![0.0; n];
    let oi = gmres(&mut a, &mut ilu, &mut SerialComm, &b, &mut x, &opts).unwrap();
    let mut x = vec![0.0; n];
    let oj = gmres(&mut a, &mut jac, &mut SerialComm, &b, &mut x, &opts).unwrap();
    let (ii, ij) = (oi.stats.counts.iters, oj.stats.counts.iters);
    println!("GMRES(30) iterations: BlockIlu0 {ii}, Jacobi {ij}");
    assert!(2 * ii <= ij, "BlockIlu0 {ii} vs Jacobi {ij}");
}

#[test]
fn ghost_columns_are_dropped() {
    let a0 = convdiff(5, 10.0);
    let n = a0.nrows;
    let op = Csr(a0.clone());
    // the same rows with couplings to columns n .. n + 3 (another PE's points)
    let wide = csr(n, n + 3, |i| {
        let (c, v) = a0.row(i);
        let mut r: Vec<(u32, f64)> = c.iter().copied().zip(v.iter().copied()).collect();
        r.push((n as u32 + (i % 3) as u32, -0.5));
        r
    });
    let f0 = BlockIlu0::new(&op, &a0).unwrap();
    let f1 = BlockIlu0::new(&op, &wide).unwrap();
    assert_eq!(f0.factors(), f1.factors());
}

#[test]
fn malformed_blocks_are_refused() {
    let n = 4;
    let op = Csr(tridiag(n));
    let bad =
        |m: CsrMatrix<f64>| matches!(BlockIlu0::new(&op, &m), Err(SolverError::InvalidInput(_)));
    // no diagonal in row 2
    assert!(bad(csr(n, n, |i| if i == 2 {
        vec![(1, 1.0)]
    } else {
        vec![(i as u32, 1.0)]
    })));
    // unsorted
    assert!(bad(csr(n, n, |i| if i == 1 {
        vec![(1, 1.0), (0, 1.0)]
    } else {
        vec![(i as u32, 1.0)]
    })));
    // zero pivot: [[1, 1], [1, 1]] in rows 0, 1
    assert!(bad(csr(n, n, |i| match i {
        0 | 1 => vec![(0, 1.0), (1, 1.0)],
        _ => vec![(i as u32, 1.0)],
    })));
    // wrong row count
    assert!(bad(tridiag(n + 1)));
}
