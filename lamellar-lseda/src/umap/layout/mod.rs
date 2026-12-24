//! The UMAP layout: schedules, the compat-style SGD kernel (vertex-centric), the initialization, and the drivers
//! (serial here; distributed E1/E2 in `dist`, feature `lamellar`).
//!
//! # Kernel
//!
//! The update of one vertex `i` in one round follows umap-learn's compatibility kernel
//! (`_optimize_layout_euclidean_single_epoch`, `umap/layouts.py`, 0.6.1) edge by edge over `i`'s row of the
//! symmetric graph: an edge whose `epoch_of_next_sample <= n` attracts `i` towards its neighbour (coefficient
//! `-2ab d^(2(b-1)) / (1 + a d^(2b))`, each coordinate's gradient clipped to `[-4, 4]`), then draws
//! `floor((n - epoch_of_next_negative_sample) / epochs_per_negative_sample)` uniform negatives and repels `i` from
//! each (`2 gamma b / ((0.001 + d^2)(1 + a d^(2b)))`, clipped), all with the same schedules, learning-rate decay,
//! precision (positions f32, coefficients f64) and pruning as the reference. Three things differ, by design:
//!
//! - **Vertex-centric, start-of-round reads.** `i` moves immediately as its edges fire (as in the reference), but the
//!   positions of all *other* vertices are read from the snapshot taken at the start of the round. The reference
//!   reads live positions while other threads write them (Hogwild). Each vertex's result is a fixed-order function
//!   of the snapshot and its own row, so the layout is bitwise identical for any number of threads, and the same in
//!   E1 and E2.
//! - **`move_other` emulation.** The reference moves both endpoints of a firing edge, and the symmetric graph has both
//!   directed copies of every edge, so each endpoint is attracted twice per firing. Here each vertex applies the
//!   attraction of its own row's edge twice (`attraction_mult = 2`), which reproduces that balance with
//!   owner-only writes: as one doubled step (default) or, with `attraction_sequential`, as two steps with the
//!   gradient re-evaluated at the moved position (the reference applies the two pulls at different times).
//! - **Negative identities.** Negative `p` of edge slot `s` of vertex `i` in epoch `n` is
//!   `floor(N h / 2^64)` with `h = mix(bits(seed, NEG + n, i) ^ (s << 24 | p))` (SplitMix64,
//!   `lamellar_solvers::seed`), instead of the reference's per-edge Tausworthe stream: uniform as well, and a
//!   function of global ids only.

#[cfg(feature = "lamellar")]
pub mod dist;
pub mod serial_edge;
pub mod sweep;

use crate::graph::LocalCsr;
use lamellar_solvers::seed::{bits, mix, uniform};
use serde::Serialize;

/// Largest supported embedding dimension.
pub const MAX_DIM: usize = 8;
const NEG_STREAM: u64 = 0x6e65_6700_0000_0000;
const INIT_STREAM: u64 = 0x696e_6974;

/// `epochs_per_sample` of each weight (umap-learn's `make_epochs_per_sample`): `n_epochs / (n_epochs w / w_max)`
/// with the ratio in f32 as there; `-1` for a weight whose sample count is not positive.
pub fn epochs_per_sample(weights: &[f32], w_max: f32, n_epochs: u32) -> Vec<f64> {
    let ne = n_epochs as f32;
    weights
        .iter()
        .map(|&w| {
            let ns = ne * (w / w_max);
            if ns > 0.0 {
                n_epochs as f64 / ns as f64
            } else {
                -1.0
            }
        })
        .collect()
}

/// The compat learning-rate schedule: `alpha_0` for the first two epochs, then `alpha_0 (1 - (n - 1) / n_epochs)`.
pub fn alpha_schedule(alpha0: f64, n_epochs: u32) -> Vec<f64> {
    let mut s = Vec::with_capacity(n_epochs as usize);
    let mut a = alpha0;
    for n in 0..n_epochs {
        s.push(a);
        a = alpha0 * (1.0 - (n as f64 / n_epochs as f64));
    }
    s
}

/// The pruning threshold `w_max / n_epochs` (f32, as numpy computes it), for `n_epochs > 10`.
pub fn prune_threshold(w_max: f32, n_epochs: u32) -> f32 {
    let ne = if n_epochs > 10 { n_epochs } else { 200 };
    w_max / ne as f32
}

/// Drop the entries below `thr` (umap-learn sets them to 0 and eliminates zeros). Returns the entries kept.
pub fn prune(g: &mut LocalCsr, thr: f32) -> usize {
    let mut cur = 0usize;
    let mut start = 0usize;
    for r in 0..g.n_rows() {
        let end = g.indptr[r + 1] as usize;
        for e in start..end {
            // keep NaN as the reference does (`w < thr` is false for NaN)
            if (g.data[e] >= thr || g.data[e].is_nan()) && g.data[e] != 0.0 {
                g.indices[cur] = g.indices[e];
                g.data[cur] = g.data[e];
                cur += 1;
            }
        }
        start = end;
        g.indptr[r + 1] = cur as u64;
    }
    g.indices.truncate(cur);
    g.data.truncate(cur);
    cur
}

/// Per-edge sampling state (umap-learn's four per-edge arrays).
#[derive(Clone, Debug, Default)]
pub struct EdgeSchedule {
    /// epochs per sample
    pub eps: Vec<f64>,
    /// epochs per negative sample (`eps / negative_sample_rate`)
    pub epns: Vec<f64>,
    /// epoch of the next sample
    pub next: Vec<f64>,
    /// epoch of the next negative sample
    pub next_neg: Vec<f64>,
}

impl EdgeSchedule {
    /// The initial state for weights `w` (global maximum `w_max`).
    pub fn new(w: &[f32], w_max: f32, n_epochs: u32, negative_sample_rate: f64) -> Self {
        let eps = epochs_per_sample(w, w_max, n_epochs);
        let epns: Vec<f64> = eps.iter().map(|&e| e / negative_sample_rate).collect();
        Self {
            next: eps.clone(),
            next_neg: epns.clone(),
            eps,
            epns,
        }
    }
}

/// Constants of the kernel.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct Kernel {
    /// curve `a`
    pub a: f64,
    /// curve `b`
    pub b: f64,
    /// repulsion strength
    pub gamma: f64,
    /// embedding dimension
    pub dim: usize,
    /// number of vertices
    pub n: u64,
    /// seed of the negatives
    pub seed: u64,
    /// attraction applications per firing (2 = `move_other`)
    pub attraction_mult: f64,
    /// apply the `attraction_mult` attractions one after the other (gradient re-evaluated at the moved position)
    /// rather than as one multiplied step
    pub attraction_sequential: bool,
}

/// Read access to start-of-round positions by global id (`dim` values).
pub trait Positions: Sync {
    /// Position of vertex `id` (NaN-filled if the provider does not hold it: a planning bug that shows up in the
    /// output).
    fn get(&self, id: u64) -> &[f32];
}

#[inline]
fn clip(v: f64) -> f64 {
    v.clamp(-4.0, 4.0)
}

#[inline]
fn rdist(x: &[f32], y: &[f32]) -> f32 {
    let mut r: f32 = 0.0;
    for (a, b) in x.iter().zip(y) {
        let d = a - b;
        r += d * d;
    }
    r
}

/// Negative sample `p` of edge slot `s` of vertex `i` in epoch `epoch`, uniform in `0..n`.
#[inline]
pub fn negative_target(seed: u64, epoch: u32, i: u64, slot: usize, p: i64, n: u64) -> u64 {
    let h =
        mix(bits(seed, NEG_STREAM + epoch as u64, i)
            ^ (((slot as u64) << 24) | (p as u64 & 0xff_ffff)));
    ((h as u128 * n as u128) >> 64) as u64
}

/// The ids this vertex will read in epoch `epoch` (attracting neighbours that fire and negatives), for planning
/// the on-demand fetch; the same decisions as [`update_vertex`], without positions.
pub fn plan_vertex(
    k: &Kernel,
    i: u64,
    cols: &[u32],
    s: &EdgeSlice<'_>,
    epoch: u32,
    out: &mut Vec<u64>,
) {
    let nf = epoch as f64;
    for e in 0..cols.len() {
        if s.next[e] <= nf {
            out.push(cols[e] as u64);
            let nneg = ((nf - s.next_neg[e]) / s.epns[e]) as i64;
            for p in 0..nneg.max(0) {
                let t = negative_target(k.seed, epoch, i, e, p, k.n);
                if t != i {
                    out.push(t);
                }
            }
        }
    }
}

/// One vertex's edge states (immutable view, for planning).
pub struct EdgeSlice<'a> {
    /// epochs per negative sample
    pub epns: &'a [f64],
    /// epoch of the next sample
    pub next: &'a [f64],
    /// epoch of the next negative sample
    pub next_neg: &'a [f64],
}

/// One vertex's edge states (mutable view, for the update).
pub struct EdgeSliceMut<'a> {
    /// epochs per sample
    pub eps: &'a [f64],
    /// epochs per negative sample
    pub epns: &'a [f64],
    /// epoch of the next sample
    pub next: &'a mut [f64],
    /// epoch of the next negative sample
    pub next_neg: &'a mut [f64],
}

/// Update vertex `i` (position `cur`, `dim` values) for epoch `epoch` with learning rate `alpha`; other vertices'
/// positions from `pos`. Returns the number of force evaluations (attractive, repulsive).
#[allow(clippy::too_many_arguments)]
pub fn update_vertex<P: Positions + ?Sized>(
    k: &Kernel,
    i: u64,
    cur: &mut [f32],
    cols: &[u32],
    s: EdgeSliceMut<'_>,
    epoch: u32,
    alpha: f64,
    pos: &P,
) -> (u64, u64) {
    let (a, b) = (k.a, k.b);
    let nf = epoch as f64;
    let (mut na, mut nr) = (0u64, 0u64);
    for e in 0..cols.len() {
        if s.next[e] > nf {
            continue;
        }
        let other = pos.get(cols[e] as u64);
        let (steps, mult) = if k.attraction_sequential {
            (k.attraction_mult as usize, 1.0)
        } else {
            (1, k.attraction_mult)
        };
        for _ in 0..steps {
            let d2 = rdist(cur, other);
            let gc = if d2 > 0.0 {
                let d2 = d2 as f64;
                -2.0 * a * b * d2.powf(b - 1.0) / (a * d2.powf(b) + 1.0)
            } else {
                0.0
            };
            for d in 0..k.dim {
                let g = clip(gc * (cur[d] - other[d]) as f64);
                cur[d] = (cur[d] as f64 + mult * g * alpha) as f32;
            }
        }
        na += 1;
        s.next[e] += s.eps[e];
        let nneg = ((nf - s.next_neg[e]) / s.epns[e]) as i64;
        for p in 0..nneg.max(0) {
            let t = negative_target(k.seed, epoch, i, e, p, k.n);
            if t == i {
                continue;
            }
            let other = pos.get(t);
            let d2 = rdist(cur, other);
            let gc = if d2 > 0.0 {
                let d2 = d2 as f64;
                2.0 * k.gamma * b / ((0.001 + d2) * (a * d2.powf(b) + 1.0))
            } else {
                0.0
            };
            if gc > 0.0 {
                for d in 0..k.dim {
                    let g = clip(gc * (cur[d] - other[d]) as f64);
                    cur[d] = (cur[d] as f64 + g * alpha) as f32;
                }
            }
            nr += 1;
        }
        s.next_neg[e] += nneg as f64 * s.epns[e];
    }
    (na, nr)
}

/// Update local vertices `block` (local indices) of graph `g` for one round: each reads `pos` (start-of-round) and
/// writes its own row of `out` (`dim` per vertex), in parallel over vertices when the feature `rayon` is on; the
/// result does not depend on the number of threads. Returns (attractive, repulsive) force evaluations.
#[allow(clippy::too_many_arguments)]
pub fn update_block<P: Positions + ?Sized>(
    k: &Kernel,
    g: &LocalCsr,
    sched: &mut EdgeSchedule,
    out: &mut [f32],
    block: std::ops::Range<usize>,
    epoch: u32,
    alpha: f64,
    pos: &P,
) -> (u64, u64) {
    let dim = k.dim;
    if block.is_empty() {
        return (0, 0);
    }
    let e0 = g.indptr[block.start] as usize;
    let e1 = g.indptr[block.end] as usize;
    // split the block's edge states and positions into per-vertex pieces
    let mut next = &mut sched.next[e0..e1];
    let mut next_neg = &mut sched.next_neg[e0..e1];
    let mut rows = &mut out[block.start * dim..block.end * dim];
    let mut items = Vec::with_capacity(block.len());
    for v in block.clone() {
        let len = (g.indptr[v + 1] - g.indptr[v]) as usize;
        let (nx, rest) = std::mem::take(&mut next).split_at_mut(len);
        next = rest;
        let (nn, rest) = std::mem::take(&mut next_neg).split_at_mut(len);
        next_neg = rest;
        let (cur, rest) = std::mem::take(&mut rows).split_at_mut(dim);
        rows = rest;
        items.push((v, cur, nx, nn));
    }
    let eps = &sched.eps;
    let epns = &sched.epns;
    let lo = g.rows.start;
    let work = |(v, cur, nx, nn): (usize, &mut [f32], &mut [f64], &mut [f64])| -> (u64, u64) {
        let r = g.row_range(v);
        let s = EdgeSliceMut {
            eps: &eps[r.clone()],
            epns: &epns[r.clone()],
            next: nx,
            next_neg: nn,
        };
        update_vertex(k, lo + v as u64, cur, &g.indices[r], s, epoch, alpha, pos)
    };
    #[cfg(feature = "rayon")]
    {
        use rayon::prelude::*;
        items
            .into_par_iter()
            .with_min_len(64)
            .map(work)
            .reduce(|| (0, 0), |x, y| (x.0 + y.0, x.1 + y.1))
    }
    #[cfg(not(feature = "rayon"))]
    {
        items
            .into_iter()
            .map(work)
            .fold((0, 0), |x, y| (x.0 + y.0, x.1 + y.1))
    }
}

/// The random initialization: coordinate `c` of the vertex with *original* id `o` is
/// `20 u(seed, INIT, o dim + c) - 10` (umap-learn's `uniform(-10, 10)`, from global ids, so the same for every PE
/// count and thread count).
pub fn random_init(seed: u64, orig_ids: impl Iterator<Item = u64>, dim: usize) -> Vec<f32> {
    let mut v = Vec::new();
    for o in orig_ids {
        for c in 0..dim as u64 {
            v.push((20.0 * uniform(seed, INIT_STREAM, o * dim as u64 + c) - 10.0) as f32);
        }
    }
    v
}

/// The compat rescaling of the initialization to `[0, 10]` per coordinate, with the global `lower` and `upper`:
/// `10 (x - lower) / span` in f32, `span = 1` where it is 0.
pub fn rescale(pos: &mut [f32], dim: usize, lower: &[f32], upper: &[f32]) {
    let span: Vec<f32> = (0..dim)
        .map(|c| {
            if upper[c] - lower[c] == 0.0 {
                1.0
            } else {
                upper[c] - lower[c]
            }
        })
        .collect();
    for row in pos.chunks_exact_mut(dim) {
        for c in 0..dim {
            row[c] = (10.0f32 * (row[c] - lower[c])) / span[c];
        }
    }
}

/// Positions from one array holding all vertices (the serial driver, and E1's replica).
pub struct AllPositions<'a> {
    /// `n x dim`
    pub data: &'a [f32],
    /// dimension
    pub dim: usize,
}

impl Positions for AllPositions<'_> {
    #[inline]
    fn get(&self, id: u64) -> &[f32] {
        let s = id as usize * self.dim;
        self.data
            .get(s..s + self.dim)
            .unwrap_or(&NAN_ROW[..self.dim])
    }
}

/// A NaN row (positions not held).
pub const NAN_ROW: [f32; MAX_DIM] = [f32::NAN; MAX_DIM];

/// Statistics of a layout run on this PE.
#[derive(Clone, Debug, Default, Serialize)]
pub struct LayoutStats {
    /// epochs run
    pub epochs: u32,
    /// rounds per epoch
    pub rounds_per_epoch: u32,
    /// attractive force evaluations
    pub attractive: u64,
    /// repulsive force evaluations
    pub repulsive: u64,
    /// seconds per epoch (wall, this PE)
    pub epoch_seconds: Vec<f64>,
    /// seconds spent planning (E2)
    pub t_plan: f64,
    /// seconds spent publishing and fetching positions (incl. barriers)
    pub t_fetch: f64,
    /// seconds spent updating vertices
    pub t_compute: f64,
    /// rows fetched from other PEs (E2: unique per round; E1: all remote rows)
    pub rows_fetched: u64,
    /// active messages (E2) or one-sided gets (E1) issued
    pub messages: u64,
    /// bytes moved (requests and replies)
    pub bytes: u64,
    /// largest ghost table (rows) held at once
    pub max_ghost_rows: u64,
}

/// Serial driver (one process holds all vertices; `g.rows == 0..n`): the same rounds and kernel as the distributed
/// modes at one PE, without communication. The reference of the distributed tests.
pub fn optimize_serial(
    k: &Kernel,
    g: &LocalCsr,
    sched: &mut EdgeSchedule,
    pos: &mut [f32],
    n_epochs: u32,
    alpha0: f64,
    rounds: u32,
) -> LayoutStats {
    let alphas = alpha_schedule(alpha0, n_epochs);
    let nl = g.n_rows();
    let rounds = rounds.max(1) as usize;
    let mut st = LayoutStats {
        epochs: n_epochs,
        rounds_per_epoch: rounds as u32,
        ..Default::default()
    };
    let mut snap = pos.to_vec();
    for ep in 0..n_epochs {
        let t0 = std::time::Instant::now();
        for r in 0..rounds {
            snap.copy_from_slice(pos);
            let blk = (r * nl / rounds)..((r + 1) * nl / rounds);
            let view = AllPositions {
                data: &snap,
                dim: k.dim,
            };
            let (a, b) = update_block(k, g, sched, pos, blk, ep, alphas[ep as usize], &view);
            st.attractive += a;
            st.repulsive += b;
        }
        st.epoch_seconds.push(t0.elapsed().as_secs_f64());
    }
    st
}
