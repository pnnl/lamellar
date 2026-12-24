//! The edge-ordered sweep of the reference compat kernel over one PE's rows (layout mode `gs`, and on one PE the
//! serial diagnostic port [`super::serial_edge`]).
//!
//! The order follows umap-learn 0.6.1's `_optimize_layout_euclidean_single_epoch` with `move_other = True`
//! (`umap/layouts.py`, BSD-3-Clause), written from that description: the PE's rows are visited in order and each
//! row's edges in order; a firing edge `(j, k)` moves `j` by the clipped attraction and `k` by its negative at once,
//! so later edges of the sweep see the moved positions; then its negatives repel `j` only. Vertices of other PEs
//! are read from `cache` (their start-of-round rows, fetched beforehand) and moved there too; the moves of remote
//! vertices are also summed into `delta`, which the caller sends to the owners at the end of the round. With all
//! rows on one PE nothing is remote and this is exactly the reference's serial sweep (with this crate's hashed
//! negatives).
//!
//! The sweep is sequential within a PE (it is a Gauss-Seidel iteration), so the result does not depend on any
//! thread count; it depends on the number of PEs (which vertices are remote, and when their moves arrive).

use super::{EdgeSchedule, Kernel, NAN_ROW, clip, negative_target, rdist};
use crate::graph::LocalCsr;

/// Where the rows of the sweep live: this PE's rows `lo..hi` in `pos`, the remote rows `ids` (sorted) in `cache`.
pub struct SweepRows<'a> {
    /// first owned global id
    pub lo: u64,
    /// end of the owned ids
    pub hi: u64,
    /// owned positions, `dim` per vertex, updated in place
    pub pos: &'a mut [f32],
    /// fetched remote ids, increasing
    pub ids: &'a [u64],
    /// their positions, updated in place
    pub cache: &'a mut [f32],
    /// the summed moves of the remote vertices (same layout as `cache`), for their owners
    pub delta: &'a mut [f32],
}

enum Slot {
    Local(usize),
    Remote(usize),
    Missing,
}

impl SweepRows<'_> {
    #[inline]
    fn slot(&self, id: u64) -> Slot {
        if id >= self.lo && id < self.hi {
            Slot::Local((id - self.lo) as usize)
        } else {
            match self.ids.binary_search(&id) {
                Ok(i) => Slot::Remote(i),
                Err(_) => Slot::Missing,
            }
        }
    }

    #[inline]
    fn read(&self, s: &Slot, dim: usize, out: &mut [f32]) {
        match *s {
            Slot::Local(i) => out.copy_from_slice(&self.pos[i * dim..(i + 1) * dim]),
            Slot::Remote(i) => out.copy_from_slice(&self.cache[i * dim..(i + 1) * dim]),
            Slot::Missing => out.copy_from_slice(&NAN_ROW[..dim]),
        }
    }
}

/// Sweep rows `blk` (local indices) of `g` for epoch `ep` with learning rate `alpha`. Returns (attractive,
/// repulsive) evaluations.
#[allow(clippy::too_many_arguments)]
pub fn sweep_block(
    k: &Kernel,
    g: &LocalCsr,
    sched: &mut EdgeSchedule,
    rows: &mut SweepRows<'_>,
    blk: std::ops::Range<usize>,
    ep: u32,
    alpha: f64,
    move_other: bool,
) -> (u64, u64) {
    let dim = k.dim;
    let (a, b) = (k.a, k.b);
    let nf = ep as f64;
    let (mut na, mut nr) = (0u64, 0u64);
    let mut cur = [0f32; super::MAX_DIM];
    let mut oth = [0f32; super::MAX_DIM];
    let (cur, oth) = (&mut cur[..dim], &mut oth[..dim]);
    for r in blk {
        let j = g.rows.start + r as u64;
        let rr = g.row_range(r);
        let start = rr.start;
        for e in rr {
            if sched.next[e] > nf {
                continue;
            }
            let kk = g.indices[e] as u64;
            cur.copy_from_slice(&rows.pos[r * dim..(r + 1) * dim]);
            let sk = rows.slot(kk);
            rows.read(&sk, dim, oth);
            let d2 = rdist(cur, oth);
            let gc = if d2 > 0.0 {
                let d2 = d2 as f64;
                -2.0 * a * b * d2.powf(b - 1.0) / (a * d2.powf(b) + 1.0)
            } else {
                0.0
            };
            let moves_other = move_other && kk != j;
            for d in 0..dim {
                let gd = clip(gc * (cur[d] - oth[d]) as f64);
                cur[d] = (cur[d] as f64 + gd * alpha) as f32;
                if moves_other {
                    let o = (oth[d] as f64 - gd * alpha) as f32;
                    if let Slot::Remote(i) = sk {
                        rows.delta[i * dim + d] += o - oth[d];
                    }
                    oth[d] = o;
                }
            }
            rows.pos[r * dim..(r + 1) * dim].copy_from_slice(cur);
            if moves_other {
                match sk {
                    Slot::Local(i) => rows.pos[i * dim..(i + 1) * dim].copy_from_slice(oth),
                    Slot::Remote(i) => rows.cache[i * dim..(i + 1) * dim].copy_from_slice(oth),
                    Slot::Missing => {}
                }
            }
            na += 1;
            sched.next[e] += sched.eps[e];
            let nneg = ((nf - sched.next_neg[e]) / sched.epns[e]) as i64;
            for p in 0..nneg.max(0) {
                let t = negative_target(k.seed, ep, j, e - start, p, k.n);
                if t == j {
                    continue;
                }
                rows.read(&rows.slot(t), dim, oth);
                let d2 = rdist(cur, oth);
                let gc = if d2 > 0.0 {
                    let d2 = d2 as f64;
                    2.0 * k.gamma * b / ((0.001 + d2) * (a * d2.powf(b) + 1.0))
                } else {
                    0.0
                };
                if gc > 0.0 {
                    for d in 0..dim {
                        let gd = clip(gc * (cur[d] - oth[d]) as f64);
                        cur[d] = (cur[d] as f64 + gd * alpha) as f32;
                    }
                }
                nr += 1;
            }
            rows.pos[r * dim..(r + 1) * dim].copy_from_slice(cur);
            sched.next_neg[e] += nneg as f64 * sched.epns[e];
        }
    }
    (na, nr)
}
