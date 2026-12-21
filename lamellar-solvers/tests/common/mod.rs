//! Test operators with known answers, and a dense reference (faer, dev-dependency).
#![allow(dead_code)]

use faer::{Mat, Side};
use lamellar_solvers::c64;
use lamellar_solvers::krylov::{DistOperator, HermitianOperator};
use std::convert::Infallible;

pub const Z: c64 = c64::new(0.0, 0.0);

/// The open tight-binding chain `H = J sum_i (|i><i+1| + |i+1><i|) + mu`, which is the one-excitation sector of the
/// open XX chain. Eigenvalues `mu + 2 J cos(k pi / (N + 1))`, eigenvectors `sqrt(2/(N+1)) sin(i k pi / (N + 1))`.
pub struct Chain {
    pub n: usize,
    pub j: f64,
    pub mu: f64,
}

impl DistOperator for Chain {
    fn global_len(&self) -> u64 {
        self.n as u64
    }
    fn local_range(&self) -> std::ops::Range<u64> {
        0..self.global_len()
    }
}

impl HermitianOperator for Chain {
    type Error = Infallible;
    fn apply(&mut self, x: &[c64], y: &mut [c64]) -> Result<(), Infallible> {
        let n = self.n;
        for i in 0..n {
            let mut s = x[i] * self.mu;
            if i > 0 {
                s += x[i - 1] * self.j;
            }
            if i + 1 < n {
                s += x[i + 1] * self.j;
            }
            y[i] = s;
        }
        Ok(())
    }
}

impl Chain {
    /// The exact `f(t, H) psi0` (f = exp(-i t lambda) or exp(-t lambda)).
    pub fn exact(&self, psi0: &[c64], t: f64, unitary: bool) -> Vec<c64> {
        let n = self.n;
        let h = (n + 1) as f64;
        let phi = |i: usize, k: usize| {
            (2.0 / h).sqrt() * ((i + 1) as f64 * (k + 1) as f64 * std::f64::consts::PI / h).sin()
        };
        let mut out = vec![Z; n];
        for k in 0..n {
            let lam = self.mu + 2.0 * self.j * ((k + 1) as f64 * std::f64::consts::PI / h).cos();
            let ov: c64 = (0..n).map(|i| psi0[i] * phi(i, k)).sum();
            let f = if unitary {
                c64::cis(-t * lam)
            } else {
                c64::new((-t * lam).exp(), 0.0)
            };
            for (i, o) in out.iter_mut().enumerate().take(n) {
                *o += f * ov * phi(i, k);
            }
        }
        out
    }
}

/// A dense Hermitian matrix (row-major).
pub struct Dense {
    pub n: usize,
    pub a: Vec<c64>,
}

impl DistOperator for Dense {
    fn global_len(&self) -> u64 {
        self.n as u64
    }
    fn local_range(&self) -> std::ops::Range<u64> {
        0..self.global_len()
    }
}

impl HermitianOperator for Dense {
    type Error = Infallible;
    fn apply(&mut self, x: &[c64], y: &mut [c64]) -> Result<(), Infallible> {
        for i in 0..self.n {
            let mut s = Z;
            for j in 0..self.n {
                s += self.a[i * self.n + j] * x[j];
            }
            y[i] = s;
        }
        Ok(())
    }
}

/// A small deterministic generator (splitmix64).
pub struct Rng(pub u64);
impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    /// uniform in [-0.5, 0.5)
    pub fn f(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64 - 0.5
    }
    pub fn c(&mut self) -> c64 {
        c64::new(self.f(), self.f())
    }
}

impl Dense {
    pub fn random(n: usize, seed: u64, real: bool) -> Self {
        let mut r = Rng(seed);
        let mut a = vec![Z; n * n];
        for i in 0..n {
            for j in i..n {
                let v = if i == j || real {
                    c64::new(r.f(), 0.0)
                } else {
                    r.c()
                };
                a[i * n + j] = v;
                a[j * n + i] = v.conj();
            }
        }
        Self { n, a }
    }

    /// `f(t, H) psi0` by a dense eigen-decomposition (faer).
    pub fn exact(&self, psi0: &[c64], t: f64, unitary: bool) -> Vec<c64> {
        let n = self.n;
        let m = Mat::<c64>::from_fn(n, n, |i, j| self.a[i * n + j]);
        let lam = m.self_adjoint_eigenvalues(Side::Lower).unwrap();
        let eig = m.self_adjoint_eigen(Side::Lower).unwrap();
        let u = eig.U();
        let mut out = vec![Z; n];
        for k in 0..n {
            let ov: c64 = (0..n).map(|i| u[(i, k)].conj() * psi0[i]).sum();
            let f = if unitary {
                c64::cis(-t * lam[k])
            } else {
                c64::new((-t * lam[k]).exp(), 0.0)
            };
            for i in 0..n {
                out[i] += u[(i, k)] * f * ov;
            }
        }
        out
    }
}

pub fn max_diff(a: &[c64], b: &[c64]) -> f64 {
    a.iter()
        .zip(b)
        .map(|(x, y)| (x - y).norm())
        .fold(0.0, f64::max)
}

pub fn bits(a: &[c64]) -> Vec<(u64, u64)> {
    a.iter().map(|z| (z.re.to_bits(), z.im.to_bits())).collect()
}

pub fn unit(n: usize, i: usize) -> Vec<c64> {
    let mut v = vec![Z; n];
    v[i] = c64::new(1.0, 0.0);
    v
}
