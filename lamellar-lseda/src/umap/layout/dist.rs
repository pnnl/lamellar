//! The distributed layout (feature `lamellar`): the rounds of [`super::optimize_serial`] over a Lamellar team, in
//! the modes of [`LayoutMode`].
//!
//! Per round of the vertex-centric modes: every PE publishes a snapshot of its vertices' positions (collective);
//! E2 plans the ids its block will read (neighbours of firing edges, negative samples; sorted, unique, remote only)
//! and fetches them with one active message per destination PE ([`crate::comm::Gather`]), `e2h` and `e2he` fetch
//! the same ids through `lamellar_solvers::dist::Published` (by rows or by elements), and E1 fetches every remote
//! row by one-sided gets (`lamellar_solvers::dist::Halo`). Then the block is updated with [`super::update_block`],
//! reading the snapshot and the fetched rows. These modes read the same start-of-round values, so they give the
//! same bits; and since the kernel is vertex-centric with fixed-order reads, so does any number of threads.
//!
//! `gs` runs the edge-ordered sweep over each PE's rows, with remote rows fetched as in E2 at the start of each round
//! and their moves sent back to the owners ([`crate::comm::Exchange`]) at its end; E3 runs the same sweep on a
//! [`crate::comm::LiveTable`] without coordination (nondeterministic).

use super::sweep::{SweepRows, sweep_block};
use super::{
    EdgeSchedule, Kernel, LayoutStats, NAN_ROW, Positions, alpha_schedule, plan_vertex,
    update_block,
};
use crate::comm::{Exchange, Gather, LiveTable};
use crate::error::LsedaError;
use crate::graph::LocalCsr;
use crate::umap::LayoutMode;
use lamellar::LamellarTeam;
use lamellar_solvers::dist::{Halo, HaloOpts, HaloPlan, IdsView, PartView, Run};
use lamellar_solvers::layout::Partition;
use std::sync::Arc;
use std::time::Instant;

/// Positions in E2: this PE's snapshot and the fetched rows (`ids` sorted).
struct OnDemand<'a> {
    lo: u64,
    hi: u64,
    dim: usize,
    snap: &'a [f32],
    ids: &'a [u64],
    vals: &'a [f32],
}

impl Positions for OnDemand<'_> {
    #[inline]
    fn get(&self, id: u64) -> &[f32] {
        let d = self.dim;
        if id >= self.lo && id < self.hi {
            let s = (id - self.lo) as usize * d;
            return &self.snap[s..s + d];
        }
        match self.ids.binary_search(&id) {
            Ok(k) => &self.vals[k * d..(k + 1) * d],
            Err(_) => &NAN_ROW[..d],
        }
    }
}

/// Positions in E2 through the halo: the published snapshot and the fetched rows.
struct HaloIds<'a, 'b> {
    view: &'a IdsView<'b, f32>,
    dim: usize,
}

impl Positions for HaloIds<'_, '_> {
    #[inline]
    fn get(&self, id: u64) -> &[f32] {
        self.view.row(id).unwrap_or(&NAN_ROW[..self.dim])
    }
}

/// Positions in E1: the halo view of the whole embedding.
struct Replica<'a, 'b> {
    view: &'a PartView<'b, f32>,
    dim: usize,
}

impl Positions for Replica<'_, '_> {
    #[inline]
    fn get(&self, id: u64) -> &[f32] {
        self.view.row(id).unwrap_or(&NAN_ROW[..self.dim])
    }
}

fn dist_err(e: lamellar_solvers::dist::DistError) -> LsedaError {
    LsedaError::Comm(format!("{e:?}"))
}

/// Options of the distributed layout.
#[derive(Clone, Copy, Debug)]
pub struct DistLayoutOpts {
    /// mode
    pub mode: LayoutMode,
    /// snapshots per epoch
    pub rounds: u32,
    /// largest request per active message (E2), rows
    pub max_per_message: usize,
}

/// **Collective.** Run `n_epochs` epochs of the layout on this PE's rows of `g` (rows `part.range(me)`), with
/// positions `pos` (`dim` per owned vertex, updated in place) and edge states `sched`.
#[allow(clippy::too_many_arguments)]
pub fn optimize_dist(
    team: &Arc<LamellarTeam>,
    part: &Partition,
    k: &Kernel,
    g: &LocalCsr,
    sched: &mut EdgeSchedule,
    pos: &mut [f32],
    n_epochs: u32,
    alpha0: f64,
    opts: DistLayoutOpts,
) -> Result<LayoutStats, LsedaError> {
    let me = team
        .team_pe_id()
        .map_err(|_| LsedaError::Comm("not in team".into()))?;
    let dim = k.dim;
    let my = part.range(me);
    let nl = (my.end - my.start) as usize;
    if g.n_rows() != nl || pos.len() != nl * dim {
        return Err(LsedaError::InvalidArgument(
            "layout: graph or positions do not match the partition".into(),
        ));
    }
    let alphas = alpha_schedule(alpha0, n_epochs);
    let rounds = opts.rounds.max(1) as usize;
    let mut st = LayoutStats {
        epochs: n_epochs,
        rounds_per_epoch: rounds as u32,
        ..Default::default()
    };
    match opts.mode {
        LayoutMode::OnDemand => {
            let mut gather = Gather::new(team, part.clone(), dim, opts.max_per_message)?;
            let mut ids: Vec<u64> = Vec::new();
            for ep in 0..n_epochs {
                let te = Instant::now();
                for r in 0..rounds {
                    let blk = (r * nl / rounds)..((r + 1) * nl / rounds);
                    let t0 = Instant::now();
                    gather.publish(pos);
                    let t1 = Instant::now();
                    plan_block(k, g, sched, blk.clone(), ep, &mut ids);
                    ids.retain(|&x| x < my.start || x >= my.end);
                    let t2 = Instant::now();
                    let vals = gather.fetch(&ids)?;
                    let t3 = Instant::now();
                    st.max_ghost_rows = st.max_ghost_rows.max(ids.len() as u64);
                    let (a, b) = gather.with_local(|snap| {
                        let view = OnDemand {
                            lo: my.start,
                            hi: my.end,
                            dim,
                            snap,
                            ids: &ids,
                            vals: &vals,
                        };
                        update_block(k, g, sched, pos, blk, ep, alphas[ep as usize], &view)
                    });
                    st.attractive += a;
                    st.repulsive += b;
                    st.t_fetch += (t1 - t0).as_secs_f64() + (t3 - t2).as_secs_f64();
                    st.t_plan += (t2 - t1).as_secs_f64();
                    st.t_compute += t3.elapsed().as_secs_f64();
                }
                st.epoch_seconds.push(te.elapsed().as_secs_f64());
            }
            gather.publish(&[]);
            st.rows_fetched = gather.counters.records;
            st.messages = gather.counters.messages;
            st.bytes = gather.counters.bytes;
        }
        LayoutMode::Sweep => {
            let mut gather = Gather::new(team, part.clone(), dim, opts.max_per_message)?;
            let mut ex = Exchange::new(team, part.clone(), 1 << 16)?;
            let mut ids: Vec<u64> = Vec::new();
            let mut delta: Vec<f32> = Vec::new();
            let mut recs: Vec<(u32, u32, f32)> = Vec::new();
            for ep in 0..n_epochs {
                let te = Instant::now();
                for r in 0..rounds {
                    let blk = (r * nl / rounds)..((r + 1) * nl / rounds);
                    let t0 = Instant::now();
                    gather.publish(pos);
                    let t1 = Instant::now();
                    plan_block(k, g, sched, blk.clone(), ep, &mut ids);
                    ids.retain(|&x| x < my.start || x >= my.end);
                    let t2 = Instant::now();
                    let mut cache = gather.fetch(&ids)?;
                    let t3 = Instant::now();
                    st.max_ghost_rows = st.max_ghost_rows.max(ids.len() as u64);
                    delta.clear();
                    delta.resize(cache.len(), 0.0);
                    let mut rows = SweepRows {
                        lo: my.start,
                        hi: my.end,
                        pos: &mut *pos,
                        ids: &ids,
                        cache: &mut cache,
                        delta: &mut delta,
                    };
                    let (a, b) = sweep_block(
                        k,
                        g,
                        sched,
                        &mut rows,
                        blk,
                        ep,
                        alphas[ep as usize],
                        k.attraction_mult > 1.0,
                    );
                    let t4 = Instant::now();
                    // the remote moves to their owners: (owner-local row, me * dim + d, value)
                    for (i, &id) in ids.iter().enumerate() {
                        for d in 0..dim {
                            let v = delta[i * dim + d];
                            if v != 0.0 {
                                ex.push(id, (me * dim + d) as u32, v)?;
                            }
                        }
                    }
                    recs.clear();
                    for bt in ex.finish() {
                        for q in 0..bt.rows.len() {
                            recs.push((bt.rows[q], bt.cols[q], bt.vals[q]));
                        }
                    }
                    // a fixed order (row, source PE, dimension), independent of arrival
                    recs.sort_unstable_by_key(|x| (x.0, x.1));
                    for &(row, col, v) in &recs {
                        let at = row as usize * dim + col as usize % dim;
                        pos[at] += v;
                    }
                    st.attractive += a;
                    st.repulsive += b;
                    st.t_fetch += (t1 - t0).as_secs_f64()
                        + (t3 - t2).as_secs_f64()
                        + t4.elapsed().as_secs_f64();
                    st.t_plan += (t2 - t1).as_secs_f64();
                    st.t_compute += (t4 - t3).as_secs_f64();
                }
                st.epoch_seconds.push(te.elapsed().as_secs_f64());
            }
            gather.publish(&[]);
            st.rows_fetched = gather.counters.records;
            st.messages = gather.counters.messages + ex.counters.messages;
            st.bytes = gather.counters.bytes + ex.counters.bytes;
        }
        LayoutMode::Async => {
            let mut live = LiveTable::new(team, part.clone(), dim, opts.max_per_message, pos)?;
            let mut ids: Vec<u64> = Vec::new();
            let mut delta: Vec<f32> = Vec::new();
            let mut start: Vec<f32> = vec![0.0; pos.len()];
            for ep in 0..n_epochs {
                let te = Instant::now();
                for r in 0..rounds {
                    let blk = (r * nl / rounds)..((r + 1) * nl / rounds);
                    let t0 = Instant::now();
                    live.load_local(pos);
                    start.copy_from_slice(pos);
                    plan_block(k, g, sched, blk.clone(), ep, &mut ids);
                    ids.retain(|&x| x < my.start || x >= my.end);
                    let t1 = Instant::now();
                    let mut cache = live.fetch(&ids)?;
                    let t2 = Instant::now();
                    st.max_ghost_rows = st.max_ghost_rows.max(ids.len() as u64);
                    delta.clear();
                    delta.resize(cache.len(), 0.0);
                    let mut rows = SweepRows {
                        lo: my.start,
                        hi: my.end,
                        pos: &mut *pos,
                        ids: &ids,
                        cache: &mut cache,
                        delta: &mut delta,
                    };
                    let (a, b) = sweep_block(
                        k,
                        g,
                        sched,
                        &mut rows,
                        blk,
                        ep,
                        alphas[ep as usize],
                        k.attraction_mult > 1.0,
                    );
                    let t3 = Instant::now();
                    // this PE's own moves as additions (remote additions that arrived meanwhile are kept)
                    for (s, p) in start.iter_mut().zip(pos.iter()) {
                        *s = *p - *s;
                    }
                    live.add_local(&start);
                    live.add_remote(&ids, &delta)?;
                    st.attractive += a;
                    st.repulsive += b;
                    st.t_plan += (t1 - t0).as_secs_f64();
                    st.t_fetch += (t2 - t1).as_secs_f64() + t3.elapsed().as_secs_f64();
                    st.t_compute += (t3 - t2).as_secs_f64();
                }
                // one barrier per epoch bounds the staleness to the epoch; nothing else is ordered
                let tq = Instant::now();
                live.quiesce();
                st.t_fetch += tq.elapsed().as_secs_f64();
                st.epoch_seconds.push(te.elapsed().as_secs_f64());
            }
            live.load_local(pos);
            st.rows_fetched = live.counters.records;
            st.messages = live.counters.messages;
            st.bytes = live.counters.bytes;
        }
        LayoutMode::OnDemandHalo | LayoutMode::OnDemandHaloElems => {
            let by_rows = opts.mode == LayoutMode::OnDemandHalo;
            let plan = HaloPlan::build(part, me, 0, 0, |_| Vec::new()).map_err(dist_err)?;
            let hopts = HaloOpts::default().with_get_piece(opts.max_per_message.max(1));
            let mut halo: Halo<f32> =
                Halo::new(team, part.clone(), plan, dim, hopts).map_err(dist_err)?;
            let mut snap = pos.to_vec();
            let mut ids: Vec<u64> = Vec::new();
            for ep in 0..n_epochs {
                let te = Instant::now();
                for r in 0..rounds {
                    let blk = (r * nl / rounds)..((r + 1) * nl / rounds);
                    snap.copy_from_slice(pos);
                    let t0 = Instant::now();
                    let res = halo
                        .with_published(&snap, |p| -> Result<[f64; 5], LsedaError> {
                            let t1 = Instant::now();
                            plan_block(k, g, sched, blk.clone(), ep, &mut ids);
                            let t2 = Instant::now();
                            let v = if by_rows {
                                p.fetch_rows(&ids)
                            } else {
                                p.fetch_ids(&ids)
                            }
                            .map_err(dist_err)?;
                            let t3 = Instant::now();
                            let fetched = v.ids().len();
                            let view = HaloIds { view: &v, dim };
                            let ab =
                                update_block(k, g, sched, pos, blk, ep, alphas[ep as usize], &view);
                            Ok([
                                ab.0 as f64,
                                ab.1 as f64,
                                (t2 - t1).as_secs_f64(),
                                t3.elapsed().as_secs_f64(),
                                fetched as f64,
                            ])
                        })
                        .map_err(dist_err)??;
                    st.attractive += res[0] as u64;
                    st.repulsive += res[1] as u64;
                    st.t_plan += res[2];
                    st.t_compute += res[3];
                    st.t_fetch += t0.elapsed().as_secs_f64() - res[2] - res[3];
                    let rows = res[4] as u64;
                    st.rows_fetched += rows;
                    st.bytes += rows * 4 * dim as u64;
                    st.max_ghost_rows = st.max_ghost_rows.max(rows);
                }
                st.epoch_seconds.push(te.elapsed().as_secs_f64());
            }
        }
        LayoutMode::Replica => {
            let n = part.n();
            let plan = HaloPlan::build(part, me, 0, 0, |_| {
                vec![Run {
                    start: 0,
                    len: n as usize,
                }]
            })
            .map_err(dist_err)?;
            let ghost_rows = plan.ghost_total() as u64;
            let mut halo: Halo<f32> =
                Halo::new(team, part.clone(), plan, dim, HaloOpts::default()).map_err(dist_err)?;
            let mut snap = pos.to_vec();
            for ep in 0..n_epochs {
                let te = Instant::now();
                for r in 0..rounds {
                    let blk = (r * nl / rounds)..((r + 1) * nl / rounds);
                    snap.copy_from_slice(pos);
                    let t0 = Instant::now();
                    let res = halo
                        .with_published(&snap, |p| -> Result<(u64, u64, f64), LsedaError> {
                            let view = if p.parts() > 0 {
                                Some(p.fetch_part(0).map_err(dist_err)?)
                            } else {
                                None
                            };
                            let t1 = Instant::now();
                            let ab = match &view {
                                Some(v) => {
                                    let rep = Replica { view: v, dim };
                                    update_block(
                                        k,
                                        g,
                                        sched,
                                        pos,
                                        blk,
                                        ep,
                                        alphas[ep as usize],
                                        &rep,
                                    )
                                }
                                None => (0, 0),
                            };
                            Ok((ab.0, ab.1, t1.elapsed().as_secs_f64()))
                        })
                        .map_err(dist_err)??;
                    st.attractive += res.0;
                    st.repulsive += res.1;
                    st.t_compute += res.2;
                    st.t_fetch += t0.elapsed().as_secs_f64() - res.2;
                    st.rows_fetched += ghost_rows;
                    st.messages += (part.np() - 1) as u64;
                    st.bytes += ghost_rows * 4 * dim as u64;
                    st.max_ghost_rows = ghost_rows;
                }
                st.epoch_seconds.push(te.elapsed().as_secs_f64());
            }
        }
    }
    Ok(st)
}

/// The sorted unique ids block `blk` reads in epoch `ep` (planning in parallel; the set does not depend on threads).
fn plan_block(
    k: &Kernel,
    g: &LocalCsr,
    sched: &EdgeSchedule,
    blk: std::ops::Range<usize>,
    ep: u32,
    ids: &mut Vec<u64>,
) {
    ids.clear();
    let lo = g.rows.start;
    let one = |v: usize, out: &mut Vec<u64>| {
        let r = g.row_range(v);
        let s = super::EdgeSlice {
            epns: &sched.epns[r.clone()],
            next: &sched.next[r.clone()],
            next_neg: &sched.next_neg[r.clone()],
        };
        plan_vertex(k, lo + v as u64, &g.indices[r], &s, ep, out);
    };
    #[cfg(feature = "rayon")]
    {
        use rayon::prelude::*;
        let parts: Vec<Vec<u64>> = blk
            .into_par_iter()
            .with_min_len(256)
            .fold(Vec::new, |mut acc, v| {
                one(v, &mut acc);
                acc
            })
            .collect();
        for p in parts {
            ids.extend(p);
        }
        ids.par_sort_unstable();
    }
    #[cfg(not(feature = "rayon"))]
    {
        for v in blk {
            one(v, ids);
        }
        ids.sort_unstable();
    }
    ids.dedup();
}
