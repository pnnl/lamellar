//! Real-time evolution of an open spin-1/2 XXZ chain, `H = J sum_i (Sx Sx + Sy Sy + delta Sz Sz)`, in the full
//! `2^L` Hilbert space (serial: one process, `SerialComm`).
//!
//! 1. XX chain (`delta = 0`), one flipped spin: the one-excitation sector is a tight-binding chain with hopping `J/2`,
//!    so `<n_i(t)> = |sum_k phi_k(i0) phi_k(i) exp(-i t J cos(k pi / (L + 1)))|^2` exactly; the run checks it.
//! 2. Heisenberg chain (`delta = 1`), Neel state: no closed form; the run checks norm and energy conservation.
//!
//! `cargo run --release --example xx_chain [L]` (default L = 12).

use lamellar_solvers::c64;
use lamellar_solvers::comm::SerialComm;
use lamellar_solvers::krylov::{self, DistOperator, Evolver, HermitianOperator, KrylovOpts};
use std::convert::Infallible;
use std::error::Error;
use std::f64::consts::PI;

/// The XXZ chain on `l` sites; basis state `s` has spin up on site `i` iff bit `i` is set.
struct Xxz {
    l: usize,
    j: f64,
    delta: f64,
}

impl DistOperator for Xxz {
    fn global_len(&self) -> u64 {
        1u64 << self.l
    }
    fn local_range(&self) -> std::ops::Range<u64> {
        0..self.global_len()
    }
}

impl HermitianOperator for Xxz {
    type Error = Infallible;
    fn apply(&mut self, x: &[c64], y: &mut [c64]) -> Result<(), Infallible> {
        for (s, ys) in y.iter_mut().enumerate() {
            let mut acc = c64::new(0.0, 0.0);
            for i in 0..self.l - 1 {
                let (a, b) = ((s >> i) & 1, (s >> (i + 1)) & 1);
                if a == b {
                    acc += x[s] * (0.25 * self.j * self.delta);
                } else {
                    acc -= x[s] * (0.25 * self.j * self.delta);
                    // S+ S- + S- S+ flips the antiparallel pair, amplitude J / 2
                    acc += x[s ^ (0b11 << i)] * (0.5 * self.j);
                }
            }
            *ys = acc;
        }
        Ok(())
    }
}

/// `<n_i> = <psi| (Sz_i + 1/2) |psi>` for every site.
fn occupations(l: usize, psi: &[c64]) -> Vec<f64> {
    (0..l)
        .map(|i| {
            psi.iter()
                .enumerate()
                .filter(|(s, _)| (s >> i) & 1 == 1)
                .map(|(_, z)| z.norm_sqr())
                .sum()
        })
        .collect()
}

fn main() -> Result<(), Box<dyn Error>> {
    let l: usize = std::env::args()
        .nth(1)
        .map(|a| a.parse())
        .transpose()?
        .unwrap_or(12);
    if !(3..=24).contains(&l) {
        return Err("L must be in 3..=24".into());
    }
    let dim = 1usize << l;
    let j = 1.0;
    let times: Vec<f64> = (1..=8).map(|k| k as f64 * 0.5).collect();
    let opts = KrylovOpts::new(30, 1e-12);
    let mut comm = SerialComm;

    // 1. XX chain, one flipped spin in the middle
    let i0 = l / 2;
    let mut op = Xxz { l, j, delta: 0.0 };
    let mut psi = vec![c64::new(0.0, 0.0); dim];
    psi[1 << i0] = c64::new(1.0, 0.0);
    let h = (l + 1) as f64;
    let phi = |i: usize, k: usize| (2.0 / h).sqrt() * ((i + 1) as f64 * k as f64 * PI / h).sin();
    let mut worst = 0.0f64;
    let stats = krylov::evolve(&mut op, &mut comm, &mut psi, &times, &opts, |_, _, t, p| {
        let n = occupations(l, p);
        for (i, ni) in n.iter().enumerate() {
            let amp: c64 = (1..=l)
                .map(|k| c64::cis(-t * j * (k as f64 * PI / h).cos()) * (phi(i0, k) * phi(i, k)))
                .sum();
            worst = worst.max((ni - amp.norm_sqr()).abs());
        }
        Ok(())
    })?;
    println!(
        "XX chain L = {l} (dim {dim}): max |<n_i> - exact| = {worst:.3e} over {} outputs; {} builds, {} matvecs",
        times.len(),
        stats.stats.counts.builds,
        stats.stats.counts.matvecs
    );
    if worst > 1e-9 {
        return Err(format!("XX chain deviates from the exact solution by {worst:e}").into());
    }

    // 2. Heisenberg chain, Neel state |0101...>
    let mut op = Xxz { l, j, delta: 1.0 };
    let neel: usize = (0..l).filter(|i| i % 2 == 1).map(|i| 1usize << i).sum();
    let mut psi = vec![c64::new(0.0, 0.0); dim];
    psi[neel] = c64::new(1.0, 0.0);
    let (e0, _) = krylov::energy(&mut op, &mut comm, &psi, false)?;
    let mut ev = Evolver::new(opts)?;
    let mut drift = 0.0f64;
    let mut stagg = Vec::new();
    let _ = ev.evolve(&mut op, &mut comm, &mut psi, &times, |op, comm, _, p| {
        let (e, nrm2) = krylov::energy(op, comm, p, false)?;
        drift = drift.max((e - e0).abs()).max((nrm2 - 1.0).abs());
        let n = occupations(l, p);
        let s: f64 = n
            .iter()
            .enumerate()
            .map(|(i, x)| if i % 2 == 1 { *x } else { -*x })
            .sum();
        stagg.push(s / l as f64);
        Ok(())
    })?;
    println!("Heisenberg L = {l}: E = {e0:.6}, max energy / norm drift = {drift:.3e}");
    println!("  staggered occupation at t = 0.5, 1.0, ...: {stagg:.4?}");
    if drift > 1e-9 {
        return Err(format!("Heisenberg run drifts by {drift:e}").into());
    }
    Ok(())
}
