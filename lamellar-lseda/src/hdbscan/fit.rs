//! The distributed stages of HDBSCAN: the mutual-reachability graph and the spanning forest, gathered to PE 0.

use super::{HdbscanParams, core_distances};
use crate::comm::Exchange;
use crate::data::Perm;
use crate::error::LsedaError;
use crate::graph::boruvka::{BoruvkaOpts, Forest, MsfEdge, boruvka_msf_keyed};
use crate::graph::union_find::DisjointSet;
use crate::graph::{
    KnnRows, LocalCsr, column_slots, knn_to_csr, merge_min, merge_min_keyed, transpose,
};
use lamellar::LamellarTeam;
use lamellar_solvers::comm::{Comm, ReduceOp};
use lamellar_solvers::dist::{DistError, Halo, HaloOpts, HaloPlan};
use lamellar_solvers::layout::Partition;
use std::sync::Arc;
use std::time::Instant;

fn de(e: DistError) -> LsedaError {
    LsedaError::Comm(format!("halo: {e:?}"))
}

/// The mutual-reachability graph of this PE's rows, its core distances and timings.
#[derive(Clone, Debug)]
pub struct Mreach {
    /// symmetric graph, weights `max(core_i, core_j, d_ij)` (edges of infinite weight dropped)
    pub graph: LocalCsr,
    /// core distances of the owned rows
    pub core: Vec<f32>,
    /// with reference ties: the tie key of each entry of `graph` (`orig_row * k + slot` of the first directed kNN
    /// entry of the edge in fast_hdbscan's Kruskal order: smallest weight, then smallest key)
    pub keys: Option<Vec<u64>>,
    /// directed kNN entries (self excluded) of this PE
    pub nnz_directed: u64,
    /// seconds: core distances + kNN matrix, transpose + merge, core fetch + weights
    pub seconds: [f64; 3],
    /// bytes the transpose sent from this PE
    pub transpose_bytes: u64,
}

/// The kNN rows as a distance matrix with tie keys `perm.invert(row) * k + slot` (see [`Mreach::keys`]; u64, so
/// any `n * k` below 2^64 is allowed).
pub fn knn_to_csr_keyed(knn: &KnnRows, perm: &Perm) -> Result<(LocalCsr, Vec<u64>), LsedaError> {
    let n = perm.n();
    if n.checked_mul(knn.k as u64).is_none() || knn.k >= 1 << 24 {
        return Err(LsedaError::InvalidArgument(
            "reference ties need n * k < 2^64 and k < 2^24".into(),
        ));
    }
    let mut out = LocalCsr::empty(knn.rows.clone());
    let mut keys = Vec::new();
    let mut row: Vec<(u32, f32, u64)> = Vec::with_capacity(knn.k);
    for r in 0..knn.len() {
        let i = knn.rows.start + r as u64;
        let oi = perm.invert(i);
        row.clear();
        for s in 0..knn.k {
            let j = knn.indices[r * knn.k + s];
            if j >= 0 && j as u64 != i {
                row.push((
                    j as u32,
                    knn.dists[r * knn.k + s],
                    oi * knn.k as u64 + s as u64,
                ));
            }
        }
        row.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)).then(a.2.cmp(&b.2)));
        row.dedup_by_key(|e| e.0);
        for &(j, d, key) in &row {
            out.indices.push(j);
            out.data.push(d);
            keys.push(key);
        }
        out.indptr[r + 1] = out.indices.len() as u64;
    }
    Ok((out, keys))
}

/// The keys of `a` (from [`knn_to_csr_keyed`]) as their kNN slots `key % k`, as f32 (exact for `k < 2^24`): what the
/// key transpose carries. The receiver rebuilds the keys from the source ids with [`slots_to_keys`].
pub fn keys_to_slots(a: &LocalCsr, keys: &[u64], k: usize) -> LocalCsr {
    LocalCsr {
        rows: a.rows.clone(),
        indptr: a.indptr.clone(),
        indices: a.indices.clone(),
        data: keys.iter().map(|&x| (x % k as u64) as f32).collect(),
    }
}

/// The tie keys of a transposed slot matrix: entry `(r, c)` holds the slot of row `c`'s kNN entry, so its key is
/// `perm.invert(c) * k + slot`.
pub fn slots_to_keys(st: &LocalCsr, perm: &Perm, k: usize) -> Vec<u64> {
    st.indices
        .iter()
        .zip(&st.data)
        .map(|(&c, &s)| perm.invert(c as u64) * k as u64 + s as u64)
        .collect()
}

/// **Collective.** Core distances and the mutual-reachability graph `max(core_i, core_j, min(d_ij, d_ji))` on the
/// union of the kNN graph and its transpose. The remote core distances are fetched once, row-granular
/// (`Published::fetch_rows`). With `ref_ties` (the permutation from original to stored ids) every entry also gets the
/// tie key of fast_hdbscan's Kruskal order ([`Mreach::keys`]; one more transpose, of the keys).
pub fn mreach_graph_dist(
    team: &Arc<LamellarTeam>,
    knn: &KnnRows,
    part: &Partition,
    p: &HdbscanParams,
    batch: usize,
    max_per_message: usize,
    ref_ties: Option<&Perm>,
) -> Result<Mreach, LsedaError> {
    let me = team
        .team_pe_id()
        .map_err(|_| LsedaError::Comm("not in team".into()))?;
    let t0 = Instant::now();
    let core = core_distances(knn, p.min_samples);
    let (a, ka) = match ref_ties {
        Some(perm) => {
            let (a, k) = knn_to_csr_keyed(knn, perm)?;
            (a, Some(k))
        }
        None => (knn_to_csr(knn), None),
    };
    let nnz_directed = a.nnz() as u64;
    let s0 = t0.elapsed().as_secs_f64();
    let t1 = Instant::now();
    let (at, ts) = transpose(team, &a, part, batch)?;
    let (mut g, mut keys) = match (ka, ref_ties) {
        (Some(ka), Some(perm)) => {
            // the keys travel as their kNN slots (small exact f32 values); the receiver knows the source row
            let kmat = keys_to_slots(&a, &ka, knn.k);
            let (kt, _) = transpose(team, &kmat, part, batch)?;
            if kt.indices != at.indices {
                return Err(LsedaError::Comm("mreach: key transpose not aligned".into()));
            }
            let kb = slots_to_keys(&kt, perm, knn.k);
            let (g, k) = merge_min_keyed(&a, &ka, &at, &kb)?;
            (g, Some(k))
        }
        _ => (merge_min(&a, &at)?, None),
    };
    drop(a);
    drop(at);
    let s1 = t1.elapsed().as_secs_f64();
    let t2 = Instant::now();
    let rows = part.range(me);
    let (rem, slot) = column_slots(&g.indices, rows.clone());
    let plan = HaloPlan::build(part, me, 0, 0, |_| Vec::new()).map_err(de)?;
    let hopts = HaloOpts::default().with_get_piece(max_per_message.max(1));
    let mut halo: Halo<f32> = Halo::new(team, part.clone(), plan, 1, hopts).map_err(de)?;
    let remcore: Vec<f32> = halo
        .with_published(&core, |pb| -> Result<Vec<f32>, LsedaError> {
            Ok(pb.fetch_rows(&rem).map_err(de)?.remote_rows().to_vec())
        })
        .map_err(de)??;
    if remcore.len() != rem.len() {
        return Err(LsedaError::Comm("mreach: core fetch length".into()));
    }
    // core distance of every column: the owned rows', then the fetched ones (in `column_slots` order)
    let mut cores = core.clone();
    cores.extend_from_slice(&remcore);
    drop(remcore);
    let fmax = |x: f32, y: f32| if y.total_cmp(&x).is_gt() { y } else { x };
    let mut wpos = 0usize;
    let mut start = 0usize;
    for r in 0..g.n_rows() {
        let end = g.indptr[r + 1] as usize;
        for e in start..end {
            let cc = cores[slot[e] as usize];
            let w = fmax(fmax(core[r], cc), g.data[e]);
            if w.is_finite() {
                g.indices[wpos] = g.indices[e];
                g.data[wpos] = w;
                if let Some(k) = keys.as_mut() {
                    k[wpos] = k[e];
                }
                wpos += 1;
            }
        }
        start = end;
        g.indptr[r + 1] = wpos as u64;
    }
    g.indices.truncate(wpos);
    g.data.truncate(wpos);
    if let Some(k) = keys.as_mut() {
        k.truncate(wpos);
    }
    let s2 = t2.elapsed().as_secs_f64();
    Ok(Mreach {
        graph: g,
        core,
        keys,
        nnz_directed,
        seconds: [s0, s1, s2],
        transpose_bytes: ts.sent.bytes,
    })
}

/// **Collective.** The spanning forest of the mutual-reachability graph (Borůvka, with the tie keys if given); `g`
/// is consumed.
pub fn forest_dist<C: Comm + ?Sized>(
    team: &Arc<LamellarTeam>,
    comm: &mut C,
    g: LocalCsr,
    keys: Option<Vec<u64>>,
    part: &Partition,
    opts: &BoruvkaOpts,
) -> Result<Forest, LsedaError> {
    boruvka_msf_keyed(team, comm, g, keys, part, opts)
}

/// Orient forest edges found with reference ties ([`Mreach::keys`]): `a` becomes the end whose original id is the row
/// of the kNN entry the key names (`key / k`), as in fast_hdbscan's edge list. Local; edges without that end are
/// left as they are.
pub fn orient_ref(edges: &mut [MsfEdge], perm: &Perm, k: usize) {
    for e in edges.iter_mut() {
        let row = perm.apply(e.key / k as u64);
        if row == e.b as u64 {
            std::mem::swap(&mut e.a, &mut e.b);
        }
    }
}

/// **Collective.** Every PE's forest edges to PE 0, sorted by `(w, min, max)` there (`None` on the other PEs). The
/// tie keys are not carried (`key == 0`); orient the edges first with [`orient_ref`] where the orientation matters.
pub fn gather_edges_root(
    team: &Arc<LamellarTeam>,
    part: &Partition,
    edges: &[MsfEdge],
    batch: usize,
) -> Result<Option<Vec<MsfEdge>>, LsedaError> {
    let me = team
        .team_pe_id()
        .map_err(|_| LsedaError::Comm("not in team".into()))?;
    let n = part.n();
    let mut offs = vec![0u64; part.np() + 1];
    for o in offs.iter_mut().skip(1) {
        *o = n;
    }
    let root = Partition::from_offsets(offs)?;
    let mut ex = Exchange::new(team, root, batch)?;
    for e in edges {
        ex.push(e.a as u64, e.b, e.w)?;
    }
    let batches = ex.finish();
    if me != 0 {
        return Ok(None);
    }
    let mut all: Vec<MsfEdge> = Vec::new();
    for b in batches {
        for k in 0..b.rows.len() {
            all.push(MsfEdge {
                a: b.rows[k],
                b: b.cols[k],
                w: b.vals[k],
                key: 0,
            });
        }
    }
    all.sort_unstable_by(|x, y| {
        x.w.total_cmp(&y.w)
            .then(x.a.min(x.b).cmp(&y.a.min(y.b)))
            .then(x.a.max(x.b).cmp(&y.a.max(y.b)))
    });
    Ok(Some(all))
}

/// Bridges between the trees of a spanning forest ([`bridge_exact`]).
#[derive(Clone, Debug, Default)]
pub struct Bridges {
    /// the bridge edges (stored ids, `a < b`, mutual-reachability weight, `key == 0`); the same on every PE
    pub edges: Vec<MsfEdge>,
    /// Borůvka rounds over the trees
    pub rounds: u32,
    /// points outside the largest tree, summed over the rounds (the sources of the searches)
    pub sources: u64,
    /// trees before bridging
    pub trees: u64,
}

/// Lexicographic order of a bridge candidate `(w, min id, max id)` as two words (smaller is better).
#[inline]
fn cand_words(w: f32, a: u64, b: u64) -> (u64, u64) {
    (((w.to_bits() as u64) << 32) | a.min(b), a.max(b))
}

/// **Collective.** Exact nearest-external bridging of a spanning forest (the `exact` bridging option): the
/// minimum spanning tree of the trees, where two trees are joined by their lightest mutual-reachability edge
/// `max(core_i, core_j, |x_i - x_j|)` over all pairs of points (euclidean, accumulated in f64, rounded to f32), not
/// only kNN pairs. Borůvka over the trees: in each round every point outside the largest tree is a source; its
/// row, core distance and tree are sent to every PE (one all-gather), every PE scans its own points against the
/// sources (brute force, `rayon` over the sources), and two all-reduces give each source its lightest edge to
/// another tree in the strict order `(w, min, max)` of stored ids. Every tree but the largest then adds its lightest
/// edge (the largest is reached through the others), so each round at least halves the number of trees.
///
/// `x` holds this PE's rows (`d` features, row-major, the stored ids of `part.range(me)`), `core` their core
/// distances, `tree` their tree labels (any id naming the tree, equal within a tree, e.g. [`Forest::labels`]).
/// Errors if a round would gather more than `max_floats` source values (sources times `d`).
#[allow(clippy::too_many_arguments)]
pub fn bridge_exact<C: Comm + ?Sized>(
    comm: &mut C,
    x: &[f32],
    d: usize,
    core: &[f32],
    tree: &[u64],
    part: &Partition,
    max_floats: usize,
) -> Result<Bridges, LsedaError> {
    let me = comm.rank();
    let rows = part.range(me);
    let nl = (rows.end - rows.start) as usize;
    if x.len() != nl * d || core.len() != nl || tree.len() != nl || d == 0 {
        return Err(LsedaError::InvalidArgument(
            "bridge_exact: rows, core distances and labels do not match".into(),
        ));
    }
    // the trees: (label, size), the same list on every PE
    let mut local: std::collections::BTreeMap<u64, u64> = Default::default();
    for &t in tree {
        *local.entry(t).or_default() += 1;
    }
    let words: Vec<u64> = local.iter().flat_map(|(&t, &c)| [t, c]).collect();
    let all = comm.allgatherv_u64(&words)?;
    let mut size: std::collections::BTreeMap<u64, u64> = Default::default();
    for p in all.data.as_chunks::<2>().0 {
        *size.entry(p[0]).or_default() += p[1];
    }
    let labels: Vec<u64> = size.keys().copied().collect();
    let mut sizes: Vec<u64> = size.values().copied().collect();
    let c = labels.len();
    let mut out = Bridges {
        trees: c as u64,
        ..Default::default()
    };
    if c <= 1 {
        return Ok(out);
    }
    let tidx: Vec<u32> = tree
        .iter()
        .map(|t| labels.binary_search(t).map(|i| i as u32).unwrap_or(0))
        .collect();
    let mut ds = DisjointSet::new(c);
    let mut alive = c;
    while alive > 1 {
        out.rounds += 1;
        if out.rounds > 64 {
            return Err(LsedaError::Comm("bridge_exact: no progress".into()));
        }
        let comp: Vec<u32> = tidx.iter().map(|&t| ds.find(t)).collect();
        // the largest tree (ties: the smallest index) has no sources
        let big = (0..c)
            .filter(|&i| ds.find(i as u32) == i as u32)
            .max_by(|&a, &b| sizes[a].cmp(&sizes[b]).then(b.cmp(&a)))
            .unwrap_or(0) as u32;
        let mine: Vec<usize> = (0..nl).filter(|&r| comp[r] != big).collect();
        // per source: id, core bits << 32 | tree, then the row as pairs of f32 bit patterns
        let wpr = 2 + d.div_ceil(2);
        let mut buf = Vec::with_capacity(mine.len() * wpr);
        for &r in &mine {
            buf.push(rows.start + r as u64);
            buf.push(((core[r].to_bits() as u64) << 32) | comp[r] as u64);
            let row = &x[r * d..r * d + d];
            for pair in row.chunks(2) {
                let lo = pair[0].to_bits() as u64;
                let hi = pair.get(1).map_or(0, |v| v.to_bits() as u64);
                buf.push(lo | (hi << 32));
            }
        }
        let mut ns = [mine.len() as u64];
        comm.allreduce_u64(&mut ns, ReduceOp::Sum)?;
        if ns[0] as usize * d > max_floats {
            return Err(LsedaError::InvalidArgument(format!(
                "bridge_exact: {} points outside the largest tree (x {d} features) exceed the limit of {max_floats} \
                 values",
                ns[0]
            )));
        }
        let g = comm.allgatherv_u64(&buf)?.data;
        let s = g.len() / wpr;
        out.sources += s as u64;
        let src = |i: usize| -> (u64, f32, u32, Vec<f32>) {
            let w = &g[i * wpr..(i + 1) * wpr];
            let mut v = Vec::with_capacity(d);
            for &p in &w[2..] {
                v.push(f32::from_bits(p as u32));
                v.push(f32::from_bits((p >> 32) as u32));
            }
            v.truncate(d);
            (w[0], f32::from_bits((w[1] >> 32) as u32), w[1] as u32, v)
        };
        // best per source: (first word, second word) of `cand_words`, the second with the target's tree in the low
        // bits ((max << 32) | tree; the tree follows from the ends, so the order is unchanged)
        let scan = |i: usize| -> (u64, u64) {
            let (id, cs, t, v) = src(i);
            let mut best = (u64::MAX, u64::MAX);
            for r in 0..nl {
                if comp[r] == t {
                    continue;
                }
                let y = &x[r * d..r * d + d];
                let mut acc = 0f64;
                for k in 0..d {
                    let z = v[k] as f64 - y[k] as f64;
                    acc += z * z;
                }
                let w = (acc.sqrt() as f32).max(cs).max(core[r]);
                if !w.is_finite() {
                    continue;
                }
                let (c1, c2) = cand_words(w, id, rows.start + r as u64);
                let c2 = (c2 << 32) | comp[r] as u64;
                if (c1, c2) < best {
                    best = (c1, c2);
                }
            }
            best
        };
        #[cfg(feature = "rayon")]
        let best: Vec<(u64, u64)> = {
            use rayon::prelude::*;
            (0..s).into_par_iter().map(scan).collect()
        };
        #[cfg(not(feature = "rayon"))]
        let best: Vec<(u64, u64)> = (0..s).map(scan).collect();
        // global lexicographic minimum per source: the first word, then the second among the PEs that hold the first
        let mut w1: Vec<u64> = best.iter().map(|b| !b.0).collect();
        comm.allreduce_u64(&mut w1, ReduceOp::Max)?;
        let mut w2: Vec<u64> = best
            .iter()
            .zip(&w1)
            .map(|(b, &m)| if !b.0 == m { !b.1 } else { 0 })
            .collect();
        comm.allreduce_u64(&mut w2, ReduceOp::Max)?;
        // the lightest edge per tree (over its sources), the same on every PE
        let mut per: std::collections::BTreeMap<u32, (u64, u64)> = Default::default();
        for i in 0..s {
            let (a, b) = (!w1[i], !w2[i]);
            if a == u64::MAX {
                continue;
            }
            let t = src(i).2;
            let e = per.entry(t).or_insert((a, b));
            if (a, b) < *e {
                *e = (a, b);
            }
        }
        if per.is_empty() {
            return Err(LsedaError::Comm(
                "bridge_exact: trees with no finite edge between them".into(),
            ));
        }
        for (t, (a, b)) in per {
            if ds.union(t, b as u32) {
                alive -= 1;
                out.edges.push(MsfEdge {
                    a: (a & 0xffff_ffff) as u32,
                    b: (b >> 32) as u32,
                    w: f32::from_bits((a >> 32) as u32),
                    key: 0,
                });
            }
        }
        // sizes by current root
        let mut ns = vec![0u64; c];
        for (i, &z) in sizes.iter().enumerate() {
            ns[ds.find(i as u32) as usize] += z;
        }
        sizes = ns;
    }
    Ok(out)
}
