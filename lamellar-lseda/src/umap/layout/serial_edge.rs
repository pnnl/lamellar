//! The serial, edge-ordered compat kernel: a diagnostic port of the reference's sweep, one PE, every row local.
//!
//! The order follows umap-learn 0.6.1's `_optimize_layout_euclidean_single_epoch` with `move_other = True`
//! (`umap/layouts.py`, BSD-3-Clause), written from that description: in every epoch the edges are visited in
//! row-major order of the symmetric graph; a firing edge `(j, k)` moves `j` by the clipped attraction and, with
//! `move_other`, `k` by its negative, immediately (later edges of the same sweep see the moved positions); then its
//! negatives repel `j` only. The negatives are this crate's hashed ids
//! ([`negative_target`](super::negative_target)) instead of the reference's per-vertex Tausworthe streams. The schedules (`epochs_per_sample`, alpha) are the shared ones, so
//! the only differences to the vertex-centric kernel are the update order and `move_other`.
//!
//! Not a production path: it is serial and exists to tell a difference of formulation (vertex-centric snapshot
//! updates) from a kernel bug when the layouts are compared against the reference.

use super::sweep::{SweepRows, sweep_block};
use super::{EdgeSchedule, Kernel, LayoutStats, alpha_schedule};
use crate::graph::LocalCsr;

/// Run `n_epochs` epochs of the edge-ordered sweep on the whole graph `g` (all rows local, `g.rows == 0..n`),
/// positions `pos` (`n * dim`, row-major) updated in place.
pub fn optimize_edge_serial(
    k: &Kernel,
    g: &LocalCsr,
    sched: &mut EdgeSchedule,
    pos: &mut [f32],
    n_epochs: u32,
    alpha0: f64,
    move_other: bool,
) -> LayoutStats {
    let alphas = alpha_schedule(alpha0, n_epochs);
    let mut st = LayoutStats {
        epochs: n_epochs,
        rounds_per_epoch: 1,
        ..Default::default()
    };
    let nl = g.n_rows();
    for ep in 0..n_epochs {
        let t0 = std::time::Instant::now();
        let mut rows = SweepRows {
            lo: g.rows.start,
            hi: g.rows.start + nl as u64,
            pos: &mut *pos,
            ids: &[],
            cache: &mut [],
            delta: &mut [],
        };
        let (a, r) = sweep_block(
            k,
            g,
            sched,
            &mut rows,
            0..nl,
            ep,
            alphas[ep as usize],
            move_other,
        );
        st.attractive += a;
        st.repulsive += r;
        st.epoch_seconds.push(t0.elapsed().as_secs_f64());
    }
    st
}
