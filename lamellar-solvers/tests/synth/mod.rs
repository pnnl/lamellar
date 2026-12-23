//! Synthetic objectives on products of Stiefel manifolds with known optima (SOLV-S2 tests; also compiled into the
//! distributed harness). Every reduction is a fold over per-piece slots (one contributor each, `-0.0` normalised),
//! so values and gradients are placement-independent: the objective side of the determinism contract.
//!
//! - Brockett: `c tr(X^H A X N)`, `A = diag(a)`, `N = diag(nw)`; minimum `c sum_k nw_desc[k] a_asc[k]`.
//! - Procrustes: `c ||X C - B||^2`; minimum `c (||C||^2 - 2 ||B C^H||_* + ||B||^2)`.
//! - Coupling: `||sum_i X_i^H D_i X_i - T||^2` over listed factors of one width (a shared `p x p` term).
//! - Injected faults: value and gradient noise, a negated gradient, a NaN after some evaluations.

#![allow(dead_code)]

use lamellar_solvers::comm::{Comm, CommError};
use lamellar_solvers::dense::{MatRef, eigh};
use lamellar_solvers::optim::{Factor, Objective, PieceId, ProductVec, StiefelProduct};
use lamellar_solvers::scalar::Scalar;

/// A uniform number in `[-0.5, 0.5)` (splitmix64 of `(seed, i)`).
pub fn rnd(seed: u64, i: u64) -> f64 {
    let mut z = seed
        ^ i.wrapping_mul(0x9e37_79b9_7f4a_7c15)
            .wrapping_add(0x632b_e59b_d9b4_e019);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64 - 0.5
}

pub fn rnd_s<S: Scalar>(seed: u64, i: u64) -> S {
    S::from_parts(rnd(seed, 2 * i), rnd(seed, 2 * i + 1))
}

fn nz(x: f64) -> f64 {
    if x == 0.0 { 0.0 } else { x }
}

#[derive(Clone, Debug)]
pub enum Term<S> {
    /// no term for this factor
    Zero,
    Brockett {
        c: f64,
        a: Vec<f64>,
        nw: Vec<f64>,
    },
    /// `C` is `p x q` row-major, `B` is `rows x q` row-major
    Procrustes {
        c: f64,
        cm: Vec<S>,
        q: usize,
        b: Vec<S>,
    },
}

#[derive(Clone, Debug)]
pub struct Coupling<S> {
    pub factors: Vec<usize>,
    /// `D_i` (diagonal, one per listed factor, length rows)
    pub d: Vec<Vec<f64>>,
    /// `T` (`p x p` Hermitian, row-major)
    pub t: Vec<S>,
    pub p: usize,
}

#[derive(Clone, Debug)]
pub struct Synth<S> {
    pub terms: Vec<Term<S>>,
    pub coupling: Option<Coupling<S>>,
    /// relative amplitude of a value perturbation `v |f| sin(1e7 f)`
    pub value_noise: f64,
    /// absolute amplitude of a gradient perturbation
    pub grad_noise: f64,
    /// what `value_noise()` reports
    pub declared_noise: Option<f64>,
    /// return `-G`
    pub flip: bool,
    /// a NaN in `G` after this many gradient evaluations
    pub nan_after: Option<u64>,
    pub grad_evals: u64,
    pub value_evals: u64,
}

impl<S: Scalar> Synth<S> {
    pub fn new(terms: Vec<Term<S>>) -> Self {
        Self {
            terms,
            coupling: None,
            value_noise: 0.0,
            grad_noise: 0.0,
            declared_noise: None,
            flip: false,
            nan_after: None,
            grad_evals: 0,
            value_evals: 0,
        }
    }

    /// The known minimum (`None` with a coupling).
    pub fn optimum(&self, factors: &[Factor]) -> Option<f64> {
        if self.coupling.is_some() {
            return None;
        }
        let mut f = 0.0;
        for (t, fa) in self.terms.iter().zip(factors) {
            f += match t {
                Term::Zero => 0.0,
                Term::Brockett { c, a, nw } => c * brockett_min(a, nw),
                Term::Procrustes { c, cm, q, b } => {
                    c * procrustes_min(cm, *q, b, fa.rows as usize, fa.cols)
                }
            };
        }
        Some(f)
    }

    fn eval<C: Comm + ?Sized>(
        &self,
        comm: &mut C,
        m: &StiefelProduct<S>,
        x: &ProductVec<S>,
        g: Option<&mut ProductVec<S>>,
    ) -> Result<f64, CommError> {
        let np = m.num_pieces();
        let pz = self.coupling.as_ref().map_or(0, |c| c.p);
        let zw = 2 * pz * pz;
        let mut buf = vec![0.0; np * (1 + zw)];
        for (&j, xs) in m.local_pieces().iter().zip(x.slices()) {
            let (fi, row0, rows) = m.piece_info(j).unwrap();
            let p = m.factors()[fi].cols;
            let r0 = row0 as usize;
            let mut v = 0.0;
            match &self.terms[fi] {
                Term::Zero => {}
                Term::Brockett { c, a, nw } => {
                    for r in 0..rows {
                        let mut s = 0.0;
                        for k in 0..p {
                            s += nw[k] * xs[r * p + k].abs2();
                        }
                        v += c * a[r0 + r] * s;
                    }
                }
                Term::Procrustes { c, cm, q, b } => {
                    for r in 0..rows {
                        for l in 0..*q {
                            let mut e = S::zero() - b[(r0 + r) * q + l];
                            for k in 0..p {
                                e += xs[r * p + k] * cm[k * q + l];
                            }
                            v += c * e.abs2();
                        }
                    }
                }
            }
            buf[j] = nz(v);
            if let Some(cp) = &self.coupling
                && let Some(ci) = cp.factors.iter().position(|&f| f == fi)
            {
                let d = &cp.d[ci];
                for k in 0..p {
                    for l in 0..p {
                        let mut z = S::zero();
                        for r in 0..rows {
                            z += (xs[r * p + k].conj() * xs[r * p + l]).mul_real(d[r0 + r]);
                        }
                        let o = np + j * zw + 2 * (k * p + l);
                        buf[o] = nz(z.re());
                        buf[o + 1] = nz(z.im());
                    }
                }
            }
        }
        comm.allreduce_sum(&mut buf)?;
        let mut f = 0.0;
        for v in &buf[..np] {
            f += *v;
        }
        let mut e = vec![S::zero(); pz * pz];
        if let Some(cp) = &self.coupling {
            let mut z = vec![(0.0f64, 0.0f64); pz * pz];
            for j in 0..np {
                for (k, zk) in z.iter_mut().enumerate() {
                    zk.0 += buf[np + j * zw + 2 * k];
                    zk.1 += buf[np + j * zw + 2 * k + 1];
                }
            }
            for k in 0..pz * pz {
                e[k] = S::from_parts(z[k].0, z[k].1) - cp.t[k];
                f += e[k].abs2();
            }
        }
        let f0 = f;
        if self.value_noise > 0.0 {
            f += self.value_noise * f0.abs().max(1.0) * (1e7 * f0).sin();
        }
        let Some(g) = g else { return Ok(f) };
        for ((&j, xs), gs) in m.local_pieces().iter().zip(x.slices()).zip(g.slices_mut()) {
            let (fi, row0, rows) = m.piece_info(j).unwrap();
            let p = m.factors()[fi].cols;
            let r0 = row0 as usize;
            gs.iter_mut().for_each(|v| *v = S::zero());
            match &self.terms[fi] {
                Term::Zero => {}
                Term::Brockett { c, a, nw } => {
                    for r in 0..rows {
                        for k in 0..p {
                            gs[r * p + k] = xs[r * p + k].mul_real(2.0 * c * a[r0 + r] * nw[k]);
                        }
                    }
                }
                Term::Procrustes { c, cm, q, b } => {
                    let mut e = vec![S::zero(); *q];
                    for r in 0..rows {
                        for (l, el) in e.iter_mut().enumerate() {
                            *el = S::zero() - b[(r0 + r) * q + l];
                            for k in 0..p {
                                *el += xs[r * p + k] * cm[k * q + l];
                            }
                        }
                        for k in 0..p {
                            let mut s = S::zero();
                            for l in 0..*q {
                                s += e[l] * cm[k * q + l].conj();
                            }
                            gs[r * p + k] = s.mul_real(2.0 * c);
                        }
                    }
                }
            }
            if let Some(cp) = &self.coupling
                && let Some(ci) = cp.factors.iter().position(|&f| f == fi)
            {
                let d = &cp.d[ci];
                for r in 0..rows {
                    for k in 0..p {
                        let mut s = S::zero();
                        for l in 0..p {
                            s += xs[r * p + l] * e[l * p + k];
                        }
                        gs[r * p + k] += s.mul_real(4.0 * d[r0 + r]);
                    }
                }
            }
            if self.grad_noise > 0.0 {
                for r in 0..rows {
                    for k in 0..p {
                        let i = ((r0 + r) * p + k) as u64;
                        gs[r * p + k] +=
                            rnd_s::<S>(f0.to_bits(), i).mul_real(2.0 * self.grad_noise);
                    }
                }
            }
            if self.flip {
                gs.iter_mut().for_each(|v| *v = -*v);
            }
        }
        Ok(f)
    }
}

impl<S: Scalar> Objective<S> for Synth<S> {
    type Error = CommError;
    fn value<C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        m: &StiefelProduct<S>,
        x: &ProductVec<S>,
    ) -> Result<f64, CommError> {
        self.value_evals += 1;
        self.eval(comm, m, x, None)
    }
    fn value_grad<C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        m: &StiefelProduct<S>,
        x: &ProductVec<S>,
        g: &mut ProductVec<S>,
    ) -> Result<f64, CommError> {
        self.grad_evals += 1;
        let f = self.eval(comm, m, x, Some(g))?;
        if self.nan_after.is_some_and(|k| self.grad_evals > k)
            && let Some(s) = g.slices_mut().next()
            && let Some(v) = s.first_mut()
        {
            *v = S::from_real(f64::NAN);
        }
        Ok(f)
    }
    fn value_noise(&self) -> Option<f64> {
        self.declared_noise
    }
}

/// `nw_desc . a_asc` over the first `p` (the Brockett minimum, `c = 1`).
pub fn brockett_min(a: &[f64], nw: &[f64]) -> f64 {
    let mut a = a.to_vec();
    a.sort_by(f64::total_cmp);
    let mut n = nw.to_vec();
    n.sort_by(|x, y| y.total_cmp(x));
    n.iter().zip(&a).map(|(x, y)| x * y).sum()
}

/// `||C||^2 - 2 ||B C^H||_* + ||B||^2`.
pub fn procrustes_min<S: Scalar>(cm: &[S], q: usize, b: &[S], rows: usize, p: usize) -> f64 {
    // M = B C^H (rows x p); M^H M (p x p)
    let mut mm = vec![S::zero(); rows * p];
    for r in 0..rows {
        for k in 0..p {
            let mut s = S::zero();
            for l in 0..q {
                s += b[r * q + l] * cm[k * q + l].conj();
            }
            mm[r * p + k] = s;
        }
    }
    let mut h = vec![S::zero(); p * p];
    for i in 0..p {
        for j in 0..p {
            let mut s = S::zero();
            for r in 0..rows {
                s += mm[r * p + i].conj() * mm[r * p + j];
            }
            h[i * p + j] = s;
        }
    }
    let (ev, _) = eigh(MatRef::from_slice(p, p, &h).unwrap()).unwrap();
    let nuc: f64 = ev.iter().map(|e| e.max(0.0).sqrt()).sum();
    let c2: f64 = cm.iter().map(|v| v.abs2()).sum();
    let b2: f64 = b.iter().map(|v| v.abs2()).sum();
    c2 - 2.0 * nuc + b2
}

/// A Brockett spectrum with a separated bottom block: `p` designated rows at `0.2 (k + 1) / p`, the rest in `[1, 2)`.
pub fn spectrum(rows: usize, p: usize, seed: u64) -> Vec<f64> {
    let mut a: Vec<f64> = (0..rows).map(|r| 1.5 + rnd(seed, r as u64)).collect();
    let mut used = Vec::new();
    for k in 0..p {
        let mut r = ((rnd(seed ^ 0xabcd, k as u64) + 0.5) * rows as f64) as usize % rows;
        while used.contains(&r) {
            r = (r + 1) % rows;
        }
        used.push(r);
        a[r] = 0.2 * (k + 1) as f64 / p as f64;
    }
    a
}

pub fn brockett<S: Scalar>(f: &Factor, c: f64, seed: u64) -> Term<S> {
    let p = f.cols;
    Term::Brockett {
        c,
        a: spectrum(f.rows as usize, p, seed),
        nw: (1..=p).map(|k| k as f64).collect(),
    }
}

pub fn procrustes<S: Scalar>(f: &Factor, q: usize, c: f64, seed: u64) -> Term<S> {
    let (rows, p) = (f.rows as usize, f.cols);
    let cm = (0..p * q).map(|i| rnd_s::<S>(seed, i as u64)).collect();
    let b = (0..rows * q)
        .map(|i| rnd_s::<S>(seed ^ 0x55, i as u64))
        .collect();
    Term::Procrustes { c, cm, q, b }
}

/// `D_i = 1 + |rnd|`, `T = diag(0.5, 1, ...) + small Hermitian`.
pub fn coupling<S: Scalar>(factors: &[Factor], list: &[usize], seed: u64) -> Coupling<S> {
    let p = factors[list[0]].cols;
    let d = list
        .iter()
        .map(|&i| {
            (0..factors[i].rows)
                .map(|r| 1.0 + rnd(seed + i as u64, r).abs())
                .collect()
        })
        .collect();
    let mut t = vec![S::zero(); p * p];
    for i in 0..p {
        for j in i..p {
            let v = if i == j {
                S::from_real(0.5 * (i + 1) as f64)
            } else {
                rnd_s::<S>(seed ^ 0x77, (i * p + j) as u64).mul_real(0.1)
            };
            t[i * p + j] = v;
            t[j * p + i] = v.conj();
        }
        t[i * p + i] = S::from_real(t[i * p + i].re());
    }
    Coupling {
        factors: list.to_vec(),
        d,
        t,
        p,
    }
}

/// This PE's pieces as `(id, data)`.
pub fn local_pieces<S: Scalar>(m: &StiefelProduct<S>, x: &ProductVec<S>) -> Vec<(PieceId, Vec<S>)> {
    m.local_pieces()
        .iter()
        .copied()
        .zip(x.slices().map(|s| s.to_vec()))
        .collect()
}

/// Every piece, from the per-PE lists.
pub fn assemble<S: Scalar>(
    n: usize,
    per_pe: impl IntoIterator<Item = Vec<(PieceId, Vec<S>)>>,
) -> Vec<Vec<S>> {
    let mut out = vec![Vec::new(); n];
    for l in per_pe {
        for (j, v) in l {
            out[j] = v;
        }
    }
    out
}

/// This PE's pieces of a vector given as every piece.
pub fn scatter<S: Scalar>(m: &StiefelProduct<S>, all: &[Vec<S>]) -> ProductVec<S> {
    let mut v = m.zeros();
    for (&j, s) in m.local_pieces().iter().zip(v.slices_mut()) {
        s.copy_from_slice(&all[j]);
    }
    v
}

/// Bitwise equality of piece lists.
pub fn bits_eq<S: Scalar>(a: &[Vec<S>], b: &[Vec<S>]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(x, y)| x.len() == y.len() && x.iter().zip(y).all(|(u, v)| u.bits_eq(*v)))
}

/// A seeded owner map with `np` PEs (some may own nothing).
pub fn random_owner(npieces: usize, np: usize, seed: u64) -> Vec<u32> {
    (0..npieces)
        .map(|j| (((rnd(seed, j as u64) + 0.5) * np as f64) as usize % np) as u32)
        .collect()
}
