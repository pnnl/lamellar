//! The multigrid driver (`linear::mg`) on the 1-D Poisson problem `-u'' = f` on `(0, 1)`, zero Dirichlet data,
//! `n = 2^k - 1` points: levels with the FD2 operator rediscretized at `h_l = 2^l h`, damped Jacobi (`ω = 2/3`), full
//! weighting and linear interpolation (`R = P^T / 2`), down to 3 points.
//!
//! - The stationary iteration `x += V(b - A x)` with V(2,2) contracts the residual by a factor `<= 0.25` per cycle,
//!   flat in `h` (within 0.05 between `n = 63` and `n = 1023`).
//! - PCG with the cycle (declared HPD) converges to `rtol = 1e-10` in at most 10 iterations for every `n`.
//! - The checks: mismatched levels are refused; an HPD cycle with `pre != post` is refused.

use lamellar_solvers::comm::SerialComm;
use lamellar_solvers::linear::mg::{Hierarchy, Level, MgOpts, Multigrid};
use lamellar_solvers::linear::{
    DistOperator, LinearOperator, LinearOpts, OpProps, Preconditioner, cg,
};
use std::convert::Infallible;

/// The FD2 operator on `n` points with spacing `h`.
struct Poisson1 {
    n: usize,
    h: f64,
}
impl DistOperator for Poisson1 {
    fn global_len(&self) -> u64 {
        self.n as u64
    }
    fn local_range(&self) -> std::ops::Range<u64> {
        0..self.n as u64
    }
}
impl Poisson1 {
    fn mul(&self, x: &[f64], y: &mut [f64]) {
        let s = 1.0 / (self.h * self.h);
        for i in 0..self.n {
            let l = if i > 0 { x[i - 1] } else { 0.0 };
            let r = if i + 1 < self.n { x[i + 1] } else { 0.0 };
            y[i] = s * (2.0 * x[i] - l - r);
        }
    }
}
impl LinearOperator<f64> for Poisson1 {
    type Error = Infallible;
    fn apply(&mut self, x: &[f64], y: &mut [f64]) -> Result<(), Infallible> {
        self.mul(x, y);
        Ok(())
    }
    fn properties(&self) -> OpProps {
        OpProps::SPD
    }
}

/// One level: the operator on `n` points, damped Jacobi, and the transfers to `(n - 1) / 2` points (none on the
/// coarsest, `n = 3`).
struct Lev {
    a: Poisson1,
    tmp: Vec<f64>,
}
impl DistOperator for Lev {
    fn global_len(&self) -> u64 {
        self.a.n as u64
    }
    fn local_range(&self) -> std::ops::Range<u64> {
        0..self.a.n as u64
    }
}
impl Level<f64> for Lev {
    type Error = Infallible;
    fn apply(&mut self, x: &[f64], y: &mut [f64]) -> Result<(), Infallible> {
        self.a.mul(x, y);
        Ok(())
    }
    fn smooth(
        &mut self,
        b: &[f64],
        x: &mut [f64],
        sweeps: u32,
        _pre: bool,
    ) -> Result<(), Infallible> {
        let d = 2.0 / (self.a.h * self.a.h);
        for _ in 0..sweeps {
            self.a.mul(x, &mut self.tmp);
            for i in 0..x.len() {
                x[i] += (2.0 / 3.0) * (b[i] - self.tmp[i]) / d;
            }
        }
        Ok(())
    }
    fn restrict(&mut self, r: &[f64], rc: &mut [f64]) -> Result<(), Infallible> {
        for (i, c) in rc.iter_mut().enumerate() {
            *c = 0.25 * (r[2 * i] + 2.0 * r[2 * i + 1] + r[2 * i + 2]);
        }
        Ok(())
    }
    fn prolong_add(&mut self, e: &[f64], x: &mut [f64]) -> Result<(), Infallible> {
        for (i, &v) in e.iter().enumerate() {
            x[2 * i] += 0.5 * v;
            x[2 * i + 1] += v;
            x[2 * i + 2] += 0.5 * v;
        }
        Ok(())
    }
    fn coarse_len(&self) -> usize {
        if self.a.n > 3 { (self.a.n - 1) / 2 } else { 0 }
    }
    fn properties(&self) -> OpProps {
        OpProps::SPD
    }
}

fn hierarchy(n: usize) -> Hierarchy<f64, Infallible> {
    let mut levels: Vec<Box<dyn Level<f64, Error = Infallible>>> = Vec::new();
    let (mut m, mut h) = (n, 1.0 / (n as f64 + 1.0));
    loop {
        levels.push(Box::new(Lev {
            a: Poisson1 { n: m, h },
            tmp: vec![0.0; m],
        }));
        if m <= 3 {
            break;
        }
        m = (m - 1) / 2;
        h *= 2.0;
    }
    Hierarchy::new(levels).unwrap()
}

fn rhs(n: usize) -> Vec<f64> {
    (0..n).map(|i| ((i * 7919) % 13) as f64 - 6.0).collect()
}

fn norm(x: &[f64]) -> f64 {
    x.iter().map(|v| v * v).sum::<f64>().sqrt()
}

#[test]
fn v_cycle_factor_is_flat_in_h() {
    let mut factors = Vec::new();
    for n in [63, 255, 1023] {
        let mut mg = Multigrid::new(hierarchy(n), MgOpts::default()).unwrap();
        let a = Poisson1 {
            n,
            h: 1.0 / (n as f64 + 1.0),
        };
        let b = rhs(n);
        let (mut x, mut r, mut z) = (vec![0.0; n], b.clone(), vec![0.0; n]);
        let r0 = norm(&r);
        let cycles = 8;
        for _ in 0..cycles {
            mg.apply_inv(&r, &mut z).unwrap();
            x.iter_mut().zip(&z).for_each(|(a, b)| *a += b);
            a.mul(&x, &mut r);
            r.iter_mut().zip(&b).for_each(|(r, b)| *r = b - *r);
        }
        let f = (norm(&r) / r0).powf(1.0 / cycles as f64);
        assert!(f <= 0.25, "n = {n}: factor {f}");
        assert_eq!(mg.counts().cycles, cycles);
        factors.push(f);
    }
    let (lo, hi) = factors
        .iter()
        .fold((f64::MAX, 0.0f64), |(l, h), &f| (l.min(f), h.max(f)));
    assert!(hi - lo <= 0.05, "factors {factors:?}");
}

#[test]
fn pcg_with_the_cycle_is_flat_in_h() {
    for n in [63, 255, 1023] {
        let mut mg = Multigrid::new(hierarchy(n), MgOpts::default().with_hpd(true)).unwrap();
        let mut a = Poisson1 {
            n,
            h: 1.0 / (n as f64 + 1.0),
        };
        let b = rhs(n);
        let mut x = vec![0.0; n];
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
            o.stats.counts.iters <= 10,
            "n = {n}: {} iterations",
            o.stats.counts.iters
        );
    }
}

#[test]
fn multigrid_checks() {
    let levels: Vec<Box<dyn Level<f64, Error = Infallible>>> = vec![
        Box::new(Lev {
            a: Poisson1 {
                n: 15,
                h: 1.0 / 16.0,
            },
            tmp: vec![0.0; 15],
        }),
        Box::new(Lev {
            a: Poisson1 { n: 3, h: 0.25 },
            tmp: vec![0.0; 3],
        }),
    ];
    assert!(Hierarchy::new(levels).is_err());
    assert!(Hierarchy::<f64, Infallible>::new(Vec::new()).is_err());
    let e = Multigrid::new(
        hierarchy(15),
        MgOpts::default().with_sweeps(2, 1).with_hpd(true),
    );
    assert!(e.is_err());
}
