//! Distributed Borůvka: the minimum spanning forest of a symmetric weighted graph distributed by rows
//! ([`super::LocalCsr`], both directions of every edge stored, weights finite and `>= 0`).
//!
//! Every vertex carries the global id of its component's root (`comp`, initially itself). One round:
//!
//! 1. the components of the remote neighbours are fetched (one publication of `comp`, one row-granular id fetch,
//!    `lamellar_solvers::dist::Published::fetch_rows`); edges inside a component are dropped from the local rows
//!    (compaction in place), and each row's lightest edge leaving its component is found;
//! 2. the lightest edge per component over this PE's rows goes to the owner of the component's root (one active
//!    message per destination PE and batch), which keeps the lightest per root;
//! 3. each root hooks onto the component at the other end of its edge; two roots that chose each other (the same
//!    edge) keep the smaller id as the root, and every root that hooked adds its edge to the forest;
//! 4. pointer jumping ([`super::union_find::jump_to_roots`]) gives every old root its new root, and every vertex
//!    reads its new label from its old root.
//!
//! Edges are compared by `(w, min(a, b), max(a, b))` (IEEE totalOrder on `w`), a strict total order, so the forest is
//! unique and the result does not depend on the arrival order of messages, the number of threads or the PE count
//! (bitwise, for a given numbering of the vertices). The loop ends when no component has an outgoing edge; the result
//! is then a spanning forest with one tree per connected component (`connected == false` when there is more than
//! one; the caller bridges the trees or reports it).
//!
//! [`boruvka_msf_keyed`] replaces the `(min, max)` tie-break by a caller's key per edge (HDBSCAN uses the position of
//! the edge's first directed kNN entry in fast_hdbscan's Kruskal order, so that the same forest is chosen among
//! equal weights; this assumes `d_ij == d_ji` bitwise where both directions are stored, as for euclidean kNN).

use super::LocalCsr;
use super::union_find::jump_to_roots;
use crate::error::LsedaError;
use lamellar::active_messaging::prelude::*;
use lamellar::darc::prelude::*;
use lamellar::{LamellarTask, LamellarTeam};
use lamellar_solvers::comm::{Comm, ReduceOp};
use lamellar_solvers::dist::{DistError, Halo, HaloOpts, HaloPlan};
use lamellar_solvers::layout::Partition;
use std::cmp::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// The lightest outgoing edge of a row: (component, edge, component at the other end).
type RowBest = Option<(u64, MsfEdge, u64)>;

/// One forest edge: global ids of its ends and its weight.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub struct MsfEdge {
    /// end in the component that hooked
    pub a: u32,
    /// other end
    pub b: u32,
    /// weight
    pub w: f32,
    /// the caller's tie key of the edge ([`boruvka_msf_keyed`]; 0 without keys)
    pub key: u64,
}

impl MsfEdge {
    /// The comparison key: `(w, min, max)`, or `(w, key)` with tie keys.
    #[inline]
    fn cmp_key(&self, o: &Self, keyed: bool) -> Ordering {
        let c = self.w.total_cmp(&o.w);
        if keyed {
            return c.then(self.key.cmp(&o.key));
        }
        c.then(self.a.min(self.b).cmp(&o.a.min(o.b)))
            .then(self.a.max(self.b).cmp(&o.a.max(o.b)))
    }
}

/// Options of [`boruvka_msf`].
#[derive(Clone, Debug)]
pub struct BoruvkaOpts {
    /// records per candidate message
    pub batch: usize,
    /// rows per id-fetch message (`HaloOpts::get_piece`)
    pub max_per_message: usize,
    /// safety limit on the rounds (Borůvka needs at most `ceil(log2 n)`)
    pub max_rounds: u32,
}

impl Default for BoruvkaOpts {
    fn default() -> Self {
        Self {
            batch: 1 << 16,
            max_per_message: 1 << 16,
            max_rounds: 64,
        }
    }
}

/// Counters and timings of [`boruvka_msf`] on this PE.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct BoruvkaStats {
    /// Borůvka rounds (the last one finds no outgoing edge)
    pub rounds: u32,
    /// pointer-jumping rounds, summed over the Borůvka rounds
    pub jump_rounds: u32,
    /// edges scanned, summed over the rounds
    pub edges_scanned: u64,
    /// candidate records sent
    pub candidates_sent: u64,
    /// candidate messages sent
    pub messages: u64,
    /// remote component labels fetched, summed over the rounds
    pub labels_fetched: u64,
    /// components alive (global) at the start of each round
    pub components_per_round: Vec<u64>,
    /// wall seconds of each round on this PE (the last, which finds no outgoing edge, included)
    pub round_seconds: Vec<f64>,
    /// seconds: label fetch, scan + compaction, candidate exchange, hooking, pointer jumping, relabelling
    pub t_fetch: f64,
    /// see `t_fetch`
    pub t_scan: f64,
    /// see `t_fetch`
    pub t_exchange: f64,
    /// see `t_fetch`
    pub t_hook: f64,
    /// see `t_fetch`
    pub t_jump: f64,
    /// see `t_fetch`
    pub t_relabel: f64,
}

/// A minimum spanning forest: the edges this PE's roots added, and global facts.
#[derive(Clone, Debug, Default)]
pub struct Forest {
    /// edges added by the roots owned by this PE (the union over the PEs is the forest)
    pub edges: Vec<MsfEdge>,
    /// connected components (trees) of the graph, global
    pub n_components: u64,
    /// one component (the forest is a spanning tree)
    pub connected: bool,
    /// the final component label (root id) of each row of this PE
    pub labels: Vec<u64>,
    /// counters
    pub stats: BoruvkaStats,
}

/// A batch of candidate edges for the owner of their roots.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct CandBatch {
    /// root, local offset at the destination
    root: Vec<u32>,
    a: Vec<u32>,
    b: Vec<u32>,
    w: Vec<f32>,
    key: Vec<u64>,
    /// the component (root id) at `b`
    to: Vec<u32>,
}

#[derive(Debug, Default)]
struct CandInbox {
    batches: Mutex<Vec<CandBatch>>,
}

#[lamellar::AmData(Clone, Debug)]
struct CandAm {
    inbox: Darc<CandInbox>,
    batch: CandBatch,
}

#[lamellar::am]
impl LamellarAM for CandAm {
    async fn exec(self) {
        let b = self.batch.clone();
        if let Ok(mut v) = self.inbox.batches.lock() {
            v.push(b);
        }
    }
}

fn de(e: DistError) -> LsedaError {
    LsedaError::Comm(format!("halo: {e:?}"))
}

/// **Collective.** The minimum spanning forest of `g` (this PE's rows `part.range(me)` of a symmetric graph with
/// `part.n() <= u32::MAX` vertices). `g` is consumed: its rows are compacted in place as edges become internal.
pub fn boruvka_msf<C: Comm + ?Sized>(
    team: &Arc<LamellarTeam>,
    comm: &mut C,
    g: LocalCsr,
    part: &Partition,
    opts: &BoruvkaOpts,
) -> Result<Forest, LsedaError> {
    boruvka_msf_keyed(team, comm, g, None, part, opts)
}

/// **Collective.** [`boruvka_msf`] with the edge order `(w, key)`: `keys` (aligned with `g.indices`) holds one tie
/// key per stored entry, equal on both stored directions of an edge and distinct between edges, so the order stays
/// strict. With the key of the first directed kNN entry of an edge in fast_hdbscan's order (`row * k + slot` on
/// original ids) the forest is the one its Kruskal pass picks among equal weights.
pub fn boruvka_msf_keyed<C: Comm + ?Sized>(
    team: &Arc<LamellarTeam>,
    comm: &mut C,
    mut g: LocalCsr,
    mut keys: Option<Vec<u64>>,
    part: &Partition,
    opts: &BoruvkaOpts,
) -> Result<Forest, LsedaError> {
    let keyed = keys.is_some();
    if keys.as_ref().is_some_and(|k| k.len() != g.nnz()) {
        return Err(LsedaError::InvalidArgument(
            "boruvka: keys do not match the graph".into(),
        ));
    }
    let me = team
        .team_pe_id()
        .map_err(|_| LsedaError::Comm("not in team".into()))?;
    let n = part.n();
    if n > u32::MAX as u64 {
        return Err(LsedaError::InvalidArgument(
            "boruvka: more than u32::MAX vertices".into(),
        ));
    }
    let rows = part.range(me);
    let (lo, nl) = (rows.start, (rows.end - rows.start) as usize);
    if g.rows != rows {
        return Err(LsedaError::InvalidArgument(
            "boruvka: rows do not match the partition".into(),
        ));
    }
    let plan = HaloPlan::build(part, me, 0, 0, |_| Vec::new()).map_err(de)?;
    let hopts = HaloOpts::default().with_get_piece(opts.max_per_message.max(1));
    let mut halo: Halo<u64> = Halo::new(team, part.clone(), plan, 1, hopts).map_err(de)?;
    let inbox = Darc::new(team, CandInbox::default())
        .block()
        .map_err(|e| LsedaError::Comm(format!("Darc: {e:?}")))?;
    let mut comp: Vec<u64> = rows.clone().collect();
    let mut st = BoruvkaStats::default();
    let mut edges: Vec<MsfEdge> = Vec::new();
    // remote columns, numbered once; `slot` maps every stored entry to its column's place in `lab`
    if g.nnz() > u32::MAX as usize {
        return Err(LsedaError::InvalidArgument(
            "boruvka: more than u32::MAX entries on one PE".into(),
        ));
    }
    let (rem, mut slot) = super::column_slots(&g.indices, rows.clone());
    if nl + rem.len() > u32::MAX as usize {
        return Err(LsedaError::InvalidArgument(
            "boruvka: too many columns on one PE".into(),
        ));
    }
    let mut lab: Vec<u64> = vec![0; nl + rem.len()];
    let np = part.np();
    loop {
        if st.rounds >= opts.max_rounds {
            return Err(LsedaError::Comm(format!(
                "boruvka: no convergence in {} rounds",
                opts.max_rounds
            )));
        }
        let mut alive = [comp
            .iter()
            .enumerate()
            .filter(|&(i, &c)| c == lo + i as u64)
            .count() as u64];
        comm.allreduce_u64(&mut alive, ReduceOp::Sum)?;
        st.components_per_round.push(alive[0]);
        st.rounds += 1;
        let tr = Instant::now();
        // 1. components of the remote neighbours still referenced (the remote ids `rem` are numbered once; each
        // stored entry keeps its column's slot in `lab`: `0..nl` local rows, `nl + i` remote id `rem[i]`)
        let t0 = Instant::now();
        let mut used = vec![false; rem.len()];
        for &sl in &slot {
            if sl as usize >= nl {
                used[sl as usize - nl] = true;
            }
        }
        let want: Vec<u64> = rem
            .iter()
            .zip(&used)
            .filter_map(|(&c, &u)| u.then_some(c))
            .collect();
        lab[..nl].copy_from_slice(&comp);
        halo.with_published(&comp, |p| -> Result<(), LsedaError> {
            let v = p.fetch_rows(&want).map_err(de)?;
            let got = v.remote_rows();
            if got.len() != want.len() {
                return Err(LsedaError::Comm("boruvka: label fetch length".into()));
            }
            let mut k = 0usize;
            for (i, &u) in used.iter().enumerate() {
                if u {
                    lab[nl + i] = got[k];
                    k += 1;
                }
            }
            Ok(())
        })
        .map_err(de)??;
        st.labels_fetched += want.len() as u64;
        st.t_fetch += t0.elapsed().as_secs_f64();
        // scan: the lightest outgoing edge of every row and the entries that stay (in parallel over rows), then the
        // in-place compaction and the lightest edge per component (sorted by component, then edge order)
        let t1 = Instant::now();
        st.edges_scanned += g.nnz() as u64;
        let row_scan = |r: usize, keep: &mut [bool]| -> RowBest {
            let (s0, s1) = (g.indptr[r] as usize, g.indptr[r + 1] as usize);
            let cv = lab[r];
            let v = (lo + r as u64) as u32;
            let mut row_best: Option<(MsfEdge, u64)> = None;
            for e in s0..s1 {
                let cu = lab[slot[e] as usize];
                if cu == cv {
                    keep[e - s0] = false;
                    continue;
                }
                keep[e - s0] = true;
                let cand = MsfEdge {
                    a: v,
                    b: g.indices[e],
                    w: g.data[e],
                    key: keys.as_ref().map_or(0, |k| k[e]),
                };
                if row_best
                    .as_ref()
                    .is_none_or(|(b, _)| cand.cmp_key(b, keyed) == Ordering::Less)
                {
                    row_best = Some((cand, cu));
                }
            }
            row_best.map(|(c, cu)| (cv, c, cu))
        };
        let mut keep = vec![false; g.nnz()];
        let mut row_best: Vec<RowBest> = vec![None; nl];
        {
            // rows split into chunks with their slices of `keep`
            let chunk = 4096usize;
            let mut parts: Vec<(usize, &mut [bool], &mut [RowBest])> = Vec::new();
            let mut krest: &mut [bool] = &mut keep;
            let mut brest: &mut [RowBest] = &mut row_best;
            let mut r0 = 0usize;
            while r0 < nl {
                let r1 = (r0 + chunk).min(nl);
                let len = (g.indptr[r1] - g.indptr[r0]) as usize;
                let (kh, kt) = std::mem::take(&mut krest).split_at_mut(len);
                let (bh, bt) = std::mem::take(&mut brest).split_at_mut(r1 - r0);
                parts.push((r0, kh, bh));
                krest = kt;
                brest = bt;
                r0 = r1;
            }
            let work = |(r0, kh, bh): &mut (usize, &mut [bool], &mut [RowBest])| {
                let base = g.indptr[*r0] as usize;
                for (i, b) in bh.iter_mut().enumerate() {
                    let r = *r0 + i;
                    let (s0, s1) = (g.indptr[r] as usize - base, g.indptr[r + 1] as usize - base);
                    *b = row_scan(r, &mut kh[s0..s1]);
                }
            };
            #[cfg(feature = "rayon")]
            {
                use rayon::prelude::*;
                parts.par_iter_mut().for_each(work);
            }
            #[cfg(not(feature = "rayon"))]
            parts.iter_mut().for_each(work);
        }
        let mut wpos = 0usize;
        let mut start = 0usize;
        for r in 0..nl {
            let end = g.indptr[r + 1] as usize;
            for e in start..end {
                if keep[e] {
                    g.indices[wpos] = g.indices[e];
                    g.data[wpos] = g.data[e];
                    slot[wpos] = slot[e];
                    if let Some(k) = keys.as_mut() {
                        k[wpos] = k[e];
                    }
                    wpos += 1;
                }
            }
            start = end;
            g.indptr[r + 1] = wpos as u64;
        }
        drop(keep);
        g.indices.truncate(wpos);
        g.data.truncate(wpos);
        slot.truncate(wpos);
        if let Some(k) = keys.as_mut() {
            k.truncate(wpos);
        }
        let mut cands: Vec<(u64, MsfEdge, u64)> = row_best.into_iter().flatten().collect();
        let by_comp = |x: &(u64, MsfEdge, u64), y: &(u64, MsfEdge, u64)| {
            x.0.cmp(&y.0).then(x.1.cmp_key(&y.1, keyed))
        };
        #[cfg(feature = "rayon")]
        {
            use rayon::prelude::*;
            cands.par_sort_unstable_by(by_comp);
        }
        #[cfg(not(feature = "rayon"))]
        cands.sort_unstable_by(by_comp);
        cands.dedup_by_key(|x| x.0);
        let best = cands;
        st.t_scan += t1.elapsed().as_secs_f64();
        let mut nc = [best.len() as u64];
        comm.allreduce_u64(&mut nc, ReduceOp::Sum)?;
        if nc[0] == 0 {
            st.round_seconds.push(tr.elapsed().as_secs_f64());
            break;
        }
        // 2. candidates to the owners of their roots
        let t2 = Instant::now();
        let mut out: Vec<CandBatch> = (0..np).map(|_| CandBatch::default()).collect();
        let mut pending: Vec<LamellarTask<()>> = Vec::new();
        for &(c, e, cu) in &best {
            let p = part
                .owner(c)
                .ok_or_else(|| LsedaError::Comm(format!("root {c} outside the partition")))?;
            let b = &mut out[p];
            b.root.push((c - part.range(p).start) as u32);
            b.a.push(e.a);
            b.b.push(e.b);
            b.w.push(e.w);
            b.key.push(e.key);
            b.to.push(cu as u32);
            if b.root.len() >= opts.batch.max(1) {
                let bt = std::mem::take(b);
                st.candidates_sent += bt.root.len() as u64;
                st.messages += 1;
                pending.push(
                    team.exec_am_pe(
                        p,
                        CandAm {
                            inbox: inbox.clone(),
                            batch: bt,
                        },
                    )
                    .spawn(),
                );
            }
        }
        for (p, b) in out.into_iter().enumerate() {
            if b.root.is_empty() {
                continue;
            }
            st.candidates_sent += b.root.len() as u64;
            st.messages += 1;
            pending.push(
                team.exec_am_pe(
                    p,
                    CandAm {
                        inbox: inbox.clone(),
                        batch: b,
                    },
                )
                .spawn(),
            );
        }
        for t in pending {
            t.block();
        }
        team.barrier();
        let batches = match inbox.batches.lock() {
            Ok(mut v) => std::mem::take(&mut *v),
            Err(_) => Vec::new(),
        };
        team.barrier();
        // the lightest candidate per owned root
        let mut chosen: Vec<Option<(MsfEdge, u64)>> = vec![None; nl];
        for b in &batches {
            for i in 0..b.root.len() {
                let r = b.root[i] as usize;
                if r >= nl {
                    return Err(LsedaError::Comm("boruvka: candidate outside".into()));
                }
                let e = MsfEdge {
                    a: b.a[i],
                    b: b.b[i],
                    w: b.w[i],
                    key: b.key[i],
                };
                if chosen[r]
                    .as_ref()
                    .is_none_or(|(c, _)| e.cmp_key(c, keyed) == Ordering::Less)
                {
                    chosen[r] = Some((e, b.to[i] as u64));
                }
            }
        }
        st.t_exchange += t2.elapsed().as_secs_f64();
        // 3. hooking: hook[c] = target component; mutual pairs keep the smaller root
        let t3 = Instant::now();
        let hook: Vec<u64> = (0..nl)
            .map(|r| chosen[r].map_or(lo + r as u64, |(_, to)| to))
            .collect();
        let mut tos: Vec<u64> = chosen.iter().flatten().map(|&(_, to)| to).collect();
        tos.sort_unstable();
        tos.dedup();
        let mut par: Vec<u64> = (lo..lo + nl as u64).collect();
        halo.with_published(&hook, |p| -> Result<(), LsedaError> {
            let v = p.fetch_rows(&tos).map_err(de)?;
            for r in 0..nl {
                let Some((e, to)) = chosen[r] else { continue };
                let c = lo + r as u64;
                let back = v
                    .row(to)
                    .ok_or_else(|| LsedaError::Comm(format!("hook {to} not fetched")))?[0];
                if back == c && c < to {
                    continue;
                }
                par[r] = to;
                edges.push(e);
            }
            Ok(())
        })
        .map_err(de)??;
        st.t_hook += t3.elapsed().as_secs_f64();
        // 4. new roots of the old roots, then the new label of every vertex
        let t4 = Instant::now();
        st.jump_rounds += jump_to_roots(&mut halo, comm, &mut par)?;
        st.t_jump += t4.elapsed().as_secs_f64();
        let t5 = Instant::now();
        let mut olds: Vec<u64> = comp.clone();
        olds.sort_unstable();
        olds.dedup();
        halo.with_published(&par, |p| -> Result<(), LsedaError> {
            let v = p.fetch_rows(&olds).map_err(de)?;
            for c in comp.iter_mut() {
                *c = v
                    .row(*c)
                    .ok_or_else(|| LsedaError::Comm(format!("root {c} not fetched")))?[0];
            }
            Ok(())
        })
        .map_err(de)??;
        st.t_relabel += t5.elapsed().as_secs_f64();
        st.round_seconds.push(tr.elapsed().as_secs_f64());
    }
    let mut cnt = [comp
        .iter()
        .enumerate()
        .filter(|&(i, &c)| c == lo + i as u64)
        .count() as u64];
    comm.allreduce_u64(&mut cnt, ReduceOp::Sum)?;
    Ok(Forest {
        edges,
        n_components: cnt[0],
        connected: cnt[0] <= 1,
        labels: comp,
        stats: st,
    })
}
