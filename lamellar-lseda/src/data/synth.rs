//! Synthetic data generated in place from a seed: every row is a function of `(seed, global row id)` only, so each
//! PE generates its own rows, nothing is stored or redistributed, and the data are the same for every PE count.
//!
//! - [`gaussian_mixture`]: `c` isotropic Gaussian clusters in `d` dimensions, centres `N(0, sep^2 I)`, unit noise;
//!   the label is the cluster.
//! - [`swiss_roll`]: the 3-D Swiss roll `(t cos t, h, t sin t)`, `t = 1.5 pi (1 + 2u)`, `h = 21 v`, plus noise,
//!   padded with noise columns to `d >= 3`; the label is `t` binned into 8 classes.

use lamellar_solvers::seed::{bits, normal, uniform};
use std::ops::Range;

const S_LABEL: u64 = 0x5359_4e00;
const S_CENTRE: u64 = 0x5359_4e10;
const S_NOISE: u64 = 0x5359_4e20;
const S_ROLL: u64 = 0x5359_4e30;

/// Rows `rows` of a Gaussian mixture: (`rows.len() * d` values, labels).
pub fn gaussian_mixture(
    seed: u64,
    d: usize,
    c: usize,
    sep: f64,
    rows: Range<u64>,
) -> (Vec<f32>, Vec<u32>) {
    let c = c.max(1) as u64;
    let mut x = Vec::with_capacity((rows.end - rows.start) as usize * d);
    let mut y = Vec::with_capacity((rows.end - rows.start) as usize);
    for i in rows {
        let lab = bits(seed, S_LABEL, i) % c;
        for j in 0..d as u64 {
            let centre = sep * normal(seed, S_CENTRE, lab * d as u64 + j);
            x.push((centre + normal(seed, S_NOISE, i * d as u64 + j)) as f32);
        }
        y.push(lab as u32);
    }
    (x, y)
}

/// Rows `rows` of a noisy Swiss roll padded to `d >= 3` columns: (values, labels).
pub fn swiss_roll(seed: u64, d: usize, noise: f64, rows: Range<u64>) -> (Vec<f32>, Vec<u32>) {
    let d = d.max(3);
    let mut x = Vec::with_capacity((rows.end - rows.start) as usize * d);
    let mut y = Vec::with_capacity((rows.end - rows.start) as usize);
    for i in rows {
        let t = 1.5 * std::f64::consts::PI * (1.0 + 2.0 * uniform(seed, S_ROLL, 2 * i));
        let h = 21.0 * uniform(seed, S_ROLL, 2 * i + 1);
        let base = [t * t.cos(), h, t * t.sin()];
        for j in 0..d {
            let b = base.get(j).copied().unwrap_or(0.0);
            x.push((b + noise * normal(seed, S_NOISE, i * d as u64 + j as u64)) as f32);
        }
        let tb = ((t / (1.5 * std::f64::consts::PI) - 1.0) / 2.0 * 8.0)
            .floor()
            .clamp(0.0, 7.0);
        y.push(tb as u32);
    }
    (x, y)
}
