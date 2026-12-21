//! The 2D heat equation `du/dt = kappa Laplace u` on the unit square with zero boundary values, discretized by the
//! 5-point Laplacian on an `nx x ny` interior grid, solved as `u(t) = exp(-t A) u(0)` with `A = -kappa Laplace_h`
//! (`Evolution::Diffusive`; serial).
//!
//! The initial value is a sum of two discrete eigenmodes `sin(p pi x) sin(q pi y)`, so the exact discrete solution is
//! known: each mode decays by `exp(-t lambda_pq)` with `lambda_pq = kappa (4/hx^2 sin^2(p pi hx/2) + 4/hy^2
//! sin^2(q pi hy/2))`. The run checks the result against it.
//!
//! `cargo run --release --example heat2d [nx ny]` (default 64 x 48).

use lamellar_solvers::c64;
use lamellar_solvers::comm::SerialComm;
use lamellar_solvers::krylov::{self, DistOperator, Evolution, HermitianOperator, KrylovOpts};
use std::convert::Infallible;
use std::error::Error;
use std::f64::consts::PI;

/// `A = -kappa Laplace_h` (symmetric positive definite), row-major `u[iy * nx + ix]`.
struct Heat {
    nx: usize,
    ny: usize,
    kappa: f64,
}

impl DistOperator for Heat {
    fn global_len(&self) -> u64 {
        (self.nx * self.ny) as u64
    }
    fn local_range(&self) -> std::ops::Range<u64> {
        0..self.global_len()
    }
}

impl HermitianOperator for Heat {
    type Error = Infallible;
    fn apply(&mut self, x: &[c64], y: &mut [c64]) -> Result<(), Infallible> {
        let (nx, ny) = (self.nx, self.ny);
        let (cx, cy) = (
            self.kappa * ((nx + 1) * (nx + 1)) as f64,
            self.kappa * ((ny + 1) * (ny + 1)) as f64,
        );
        for iy in 0..ny {
            for ix in 0..nx {
                let k = iy * nx + ix;
                let mut s = x[k] * (2.0 * (cx + cy));
                if ix > 0 {
                    s -= x[k - 1] * cx;
                }
                if ix + 1 < nx {
                    s -= x[k + 1] * cx;
                }
                if iy > 0 {
                    s -= x[k - nx] * cy;
                }
                if iy + 1 < ny {
                    s -= x[k + nx] * cy;
                }
                y[k] = s;
            }
        }
        Ok(())
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let a: Vec<usize> = std::env::args()
        .skip(1)
        .map(|s| s.parse())
        .collect::<Result<_, _>>()?;
    let (nx, ny) = match a.as_slice() {
        [] => (64, 48),
        [nx, ny] if *nx >= 4 && *ny >= 4 => (*nx, *ny),
        _ => return Err("usage: heat2d [nx ny], nx, ny >= 4".into()),
    };
    let kappa = 0.1;
    let (hx, hy) = (1.0 / (nx + 1) as f64, 1.0 / (ny + 1) as f64);
    let mode = |p: f64, q: f64| -> (Vec<f64>, f64) {
        let v = (0..nx * ny)
            .map(|k| {
                ((k % nx + 1) as f64 * p * PI * hx).sin()
                    * ((k / nx + 1) as f64 * q * PI * hy).sin()
            })
            .collect();
        let s = |h: f64, r: f64| 4.0 / (h * h) * (r * PI * h / 2.0).sin().powi(2);
        (v, kappa * (s(hx, p) + s(hy, q)))
    };
    let (m1, l1) = mode(1.0, 1.0);
    let (m2, l2) = mode(3.0, 2.0);
    let mut u: Vec<c64> = m1
        .iter()
        .zip(&m2)
        .map(|(a, b)| c64::new(a + 0.5 * b, 0.0))
        .collect();
    let times = [0.01, 0.05, 0.1, 0.2, 0.5];
    let opts = KrylovOpts::new(30, 1e-12).with_evolution(Evolution::Diffusive);
    let mut op = Heat { nx, ny, kappa };
    let mut worst = 0.0f64;
    let stats = krylov::evolve(
        &mut op,
        &mut SerialComm,
        &mut u,
        &times,
        &opts,
        |_, _, t, u| {
            let (f1, f2) = ((-t * l1).exp(), (-t * l2).exp());
            for (k, z) in u.iter().enumerate() {
                worst = worst
                    .max((z.re - (f1 * m1[k] + 0.5 * f2 * m2[k])).abs())
                    .max(z.im.abs());
            }
            Ok(())
        },
    )?;
    println!(
        "heat2d {nx} x {ny}: max |u - exact| = {worst:.3e} at t = {times:?}; {} builds, {} matvecs",
        stats.stats.counts.builds, stats.stats.counts.matvecs
    );
    if worst > 1e-9 {
        return Err(
            format!("heat2d deviates from the exact discrete solution by {worst:e}").into(),
        );
    }
    Ok(())
}
