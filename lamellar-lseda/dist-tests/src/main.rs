//! The distributed test harness of lamellar-lseda. Every PE runs the same subcommands; each ends with an agreed
//! PASS / FAIL line on PE 0 and `DIGEST` lines (bit-pattern hashes of results) that a driver compares across thread
//! counts (and, where the result is P-independent, across PE counts).
//!
//! ```text
//! lseda-dist [all | transpose | fuzzy | layout | hdbscan] -- <launcher options, e.g. --pes 4 --lamellae shmem>
//! ```
//!
//! - `transpose`: the distributed transpose of a seeded random matrix against the serial transpose, bitwise, with
//!   large and tiny batches.
//! - `fuzzy`: bandwidths, memberships and the fuzzy union of a seeded Gaussian mixture's exact kNN graph, distributed
//!   against serial, bitwise.
//! - `layout`: E1 against E2 bitwise (1 and 3 rounds per epoch), and with 1 round against the serial driver
//!   bitwise (one round per epoch makes the layout independent of the partition).
//! - `hdbscan`: the mutual-reachability graph and the Borůvka forest against serial oracles (Kruskal) bitwise, and the
//!   extracted labels, on a connected and on a disconnected kNN graph (spanning forest, `connected == false`).
//!
//! Threads: `LSEDA_THREADS` (rayon threads per PE, default 1).

// The expansion of `#[lamellar::main]` (runtime code) trips `manual_div_ceil`.
#![allow(clippy::manual_div_ceil)]

use lamellar::{LamellarTeam, LamellarWorld};
use lamellar_lseda::bench::{digest_f32, digest_u32};
use lamellar_lseda::data::Perm as KeyPerm;
use lamellar_lseda::data::{Perm, synth};
use lamellar_lseda::graph::boruvka::{BoruvkaOpts, boruvka_msf, boruvka_msf_keyed};
use lamellar_lseda::graph::union_find::DisjointSet;
use lamellar_lseda::graph::{
    KnnRows, LocalCsr, knn_bruteforce, knn_to_csr, merge_min, merge_min_keyed, msf_kruskal,
    msf_kruskal_keyed, transpose, transpose_local,
};
use lamellar_lseda::hdbscan::bridge_exact_serial;
use lamellar_lseda::hdbscan::fit::{
    bridge_exact, gather_edges_root, keys_to_slots, knn_to_csr_keyed, mreach_graph_dist,
    slots_to_keys,
};
use lamellar_lseda::hdbscan::tree as hdbscan_tree;
use lamellar_lseda::hdbscan::{HdbscanParams, core_distances};
use lamellar_lseda::umap::fit::{Init, fuzzy_graph_dist, init_positions, layout_setup};
use lamellar_lseda::umap::fuzzy::{finite_sum, fuzzy_rows};
use lamellar_lseda::umap::layout::dist::{DistLayoutOpts, optimize_dist};
use lamellar_lseda::umap::layout::optimize_serial;
use lamellar_lseda::umap::layout::serial_edge::optimize_edge_serial;
use lamellar_lseda::umap::symmetrize::fuzzy_union_in_place;
use lamellar_lseda::umap::{LayoutMode, UmapParams};
use lamellar_solvers::comm::{Comm, SerialComm, TeamComm, any_failed};
use lamellar_solvers::dist::{Halo, HaloOpts, HaloPlan};
use lamellar_solvers::layout::Partition;
use lamellar_solvers::seed::{bits, uniform};
use std::sync::Arc;
use std::time::Instant;

type R = Result<(), String>;

macro_rules! ensure {
    ($c:expr, $($fmt:tt)*) => {
        if !$c {
            return Err(format!($($fmt)*));
        }
    };
}

fn e2s<E: std::fmt::Debug>(e: E) -> String {
    format!("{e:?}")
}

struct Ctx {
    team: Arc<LamellarTeam>,
    comm: TeamComm,
    me: usize,
    np: usize,
}

impl Ctx {
    fn digest(&self, name: &str, d: u64) {
        if self.me == 0 {
            println!(
                "DIGEST np={} threads={} {name} {d:016x}",
                self.np,
                rayon::current_num_threads()
            );
        }
    }
}

/// Rows `rows` of a full matrix (serial).
fn slice_rows(g: &LocalCsr, rows: std::ops::Range<u64>) -> LocalCsr {
    let (a, b) = (rows.start as usize, rows.end as usize);
    let (ea, eb) = (g.indptr[a] as usize, g.indptr[b] as usize);
    LocalCsr {
        rows,
        indptr: g.indptr[a..=b].iter().map(|&p| p - ea as u64).collect(),
        indices: g.indices[ea..eb].to_vec(),
        data: g.data[ea..eb].to_vec(),
    }
}

fn same_csr(a: &LocalCsr, b: &LocalCsr) -> Result<(), String> {
    ensure!(
        a.rows == b.rows && a.indptr == b.indptr,
        "row structure differs"
    );
    ensure!(a.indices == b.indices, "columns differ");
    let bad = a
        .data
        .iter()
        .zip(&b.data)
        .filter(|(x, y)| x.to_bits() != y.to_bits())
        .count();
    ensure!(bad == 0, "{bad} weights differ");
    Ok(())
}

fn random_matrix(n: u64) -> LocalCsr {
    let mut g = LocalCsr::empty(0..n);
    for i in 0..n {
        let deg = 1 + bits(5, 0, i) % 12;
        let mut row: Vec<u32> = (0..deg)
            .map(|t| (bits(5, 1, i * 16 + t) % n) as u32)
            .collect();
        row.sort_unstable();
        row.dedup();
        for (t, c) in row.into_iter().enumerate() {
            g.indices.push(c);
            g.data.push(uniform(5, 2, i * 16 + t as u64) as f32 + 0.01);
        }
        g.indptr[i as usize + 1] = g.indices.len() as u64;
    }
    g
}

fn t_transpose(cx: &mut Ctx) -> R {
    let n = 3001u64;
    let full = random_matrix(n);
    let part = Partition::equal(n, cx.np).map_err(e2s)?;
    let mine = slice_rows(&full, part.range(cx.me));
    let oracle = slice_rows(&transpose_local(&full, n), part.range(cx.me));
    for batch in [1 << 16, 7] {
        let (t, st) = transpose(&cx.team, &mine, &part, batch).map_err(e2s)?;
        same_csr(&t, &oracle).map_err(|e| format!("batch {batch}: {e}"))?;
        ensure!(
            st.received as usize == oracle.nnz(),
            "received {} of {}",
            st.received,
            oracle.nnz()
        );
    }
    Ok(())
}

const N_SYN: u64 = 2000;

fn synthetic_knn() -> (Vec<f32>, KnnRows) {
    let (x, _) = synth::gaussian_mixture(11, 10, 6, 4.0, 0..N_SYN);
    let knn = knn_bruteforce(&x, 10, 0..N_SYN, 15);
    (x, knn)
}

fn knn_slice(k: &KnnRows, rows: std::ops::Range<u64>) -> KnnRows {
    let (a, b) = (rows.start as usize * k.k, rows.end as usize * k.k);
    KnnRows {
        rows,
        k: k.k,
        indices: k.indices[a..b].to_vec(),
        dists: k.dists[a..b].to_vec(),
    }
}

/// The serial fuzzy graph of all rows.
fn serial_graph(knn: &KnnRows, p: &UmapParams) -> (Vec<f32>, Vec<f32>, LocalCsr) {
    let (s, c) = finite_sum(knn);
    let fr = fuzzy_rows(
        knn,
        p.n_neighbors,
        p.n_iter,
        p.local_connectivity,
        p.bandwidth,
        s / c as f64,
    );
    let at = transpose_local(&fr.graph, knn.rows.end);
    let mut g = fr.graph;
    fuzzy_union_in_place(&mut g, at, p.set_op_mix_ratio).expect("union");
    (fr.sigmas, fr.rhos, g)
}

fn t_fuzzy(cx: &mut Ctx) -> R {
    let p = UmapParams::default();
    let (_, knn) = synthetic_knn();
    let part = Partition::equal(N_SYN, cx.np).map_err(e2s)?;
    let my = part.range(cx.me);
    let (sig, rho, g) = serial_graph(&knn, &p);
    let fz = fuzzy_graph_dist(
        &cx.team,
        &mut cx.comm,
        &knn_slice(&knn, my.clone()),
        &part,
        &p,
        1 << 16,
    )
    .map_err(e2s)?;
    let (a, b) = (my.start as usize, my.end as usize);
    let bad = |x: &[f32], y: &[f32]| {
        x.iter()
            .zip(y)
            .filter(|(u, v)| u.to_bits() != v.to_bits())
            .count()
    };
    ensure!(bad(&fz.sigmas, &sig[a..b]) == 0, "sigma differs");
    ensure!(bad(&fz.rhos, &rho[a..b]) == 0, "rho differs");
    same_csr(&fz.graph, &slice_rows(&g, my)).map_err(|e| format!("graph: {e}"))?;
    let rho0 = rho.iter().filter(|&&r| r == 0.0).count();
    ensure!(
        rho0 == 0,
        "{rho0} rows with rho = 0 (the global-mean floor would make the test fragile)"
    );
    Ok(())
}

/// Gather `dim`-wide rows to PE 0 (new-id order).
fn gather(cx: &Ctx, part: &Partition, dim: usize, x: &[f32]) -> Result<Option<Vec<f32>>, String> {
    let plan = HaloPlan::build(part, cx.me, 0, 0, |_| Vec::new()).map_err(e2s)?;
    let mut h: Halo<f32> =
        Halo::new(&cx.team, part.clone(), plan, dim, HaloOpts::default()).map_err(e2s)?;
    h.gather_to_root(x).map_err(e2s)
}

fn t_layout(cx: &mut Ctx) -> R {
    let mut p = UmapParams {
        n_epochs: Some(40),
        ..Default::default()
    };
    let (_, knn) = synthetic_knn();
    let part = Partition::equal(N_SYN, cx.np).map_err(e2s)?;
    let my = part.range(cx.me);
    let perm = Perm::identity(N_SYN);
    let fz = fuzzy_graph_dist(
        &cx.team,
        &mut cx.comm,
        &knn_slice(&knn, my.clone()),
        &part,
        &p,
        1 << 16,
    )
    .map_err(e2s)?;
    let mut g = fz.graph;
    let setup = layout_setup(&mut cx.comm, &mut g, N_SYN, &p).map_err(e2s)?;
    let pos0 =
        init_positions(&mut cx.comm, &part, cx.me, &perm, 2, p.seed, &Init::Random).map_err(e2s)?;
    let run = |cx: &mut Ctx, mode: LayoutMode, rounds: u32| -> Result<Vec<f32>, String> {
        let mut sched = setup.sched.clone();
        let mut pos = pos0.clone();
        let opts = DistLayoutOpts {
            mode,
            rounds,
            max_per_message: 97,
        };
        optimize_dist(
            &cx.team,
            &part,
            &setup.kernel,
            &g,
            &mut sched,
            &mut pos,
            setup.n_epochs,
            p.learning_rate,
            opts,
        )
        .map_err(e2s)?;
        Ok(pos)
    };
    let e2r1 = run(cx, LayoutMode::OnDemand, 1)?;
    let e1r1 = run(cx, LayoutMode::Replica, 1)?;
    ensure!(e2r1.iter().all(|v| v.is_finite()), "non-finite positions");
    ensure!(
        digest_f32(&e2r1) == digest_f32(&e1r1),
        "E1 and E2 differ (1 round)"
    );
    let e2r3 = run(cx, LayoutMode::OnDemand, 3)?;
    let e1r3 = run(cx, LayoutMode::Replica, 3)?;
    ensure!(
        digest_f32(&e2r3) == digest_f32(&e1r3),
        "E1 and E2 differ (3 rounds)"
    );
    for m in [LayoutMode::OnDemandHalo, LayoutMode::OnDemandHaloElems] {
        let e2hr1 = run(cx, m, 1)?;
        let e2hr3 = run(cx, m, 3)?;
        ensure!(
            digest_f32(&e2hr1) == digest_f32(&e2r1) && digest_f32(&e2hr3) == digest_f32(&e2r3),
            "E2 through the halo ({}) differs from E2",
            m.name()
        );
    }
    // serial reference (one round per epoch: independent of the partition)
    p.layout_mode = LayoutMode::OnDemand;
    let (_, _, mut gs) = serial_graph(&knn, &p);
    let mut sc = SerialComm;
    let mut ss = layout_setup(&mut sc, &mut gs, N_SYN, &p).map_err(e2s)?;
    let mut ps = init_positions(
        &mut sc,
        &Partition::equal(N_SYN, 1).map_err(e2s)?,
        0,
        &perm,
        2,
        p.seed,
        &Init::Random,
    )
    .map_err(e2s)?;
    optimize_serial(
        &ss.kernel,
        &gs,
        &mut ss.sched,
        &mut ps,
        ss.n_epochs,
        p.learning_rate,
        1,
    );
    let (a, b) = (my.start as usize * 2, my.end as usize * 2);
    ensure!(
        digest_f32(&e2r1) == digest_f32(&ps[a..b]),
        "distributed (1 round) differs from serial"
    );
    // the per-PE sweep (gs): finite, and on one PE the serial reference sweep
    let gsr1 = run(cx, LayoutMode::Sweep, 1)?;
    ensure!(
        gsr1.iter().all(|v| v.is_finite()),
        "gs: non-finite positions"
    );
    if cx.np == 1 {
        let mut ss = layout_setup(&mut sc, &mut gs, N_SYN, &p).map_err(e2s)?;
        let mut pr = init_positions(
            &mut sc,
            &Partition::equal(N_SYN, 1).map_err(e2s)?,
            0,
            &perm,
            2,
            p.seed,
            &Init::Random,
        )
        .map_err(e2s)?;
        optimize_edge_serial(
            &ss.kernel,
            &gs,
            &mut ss.sched,
            &mut pr,
            ss.n_epochs,
            p.learning_rate,
            p.move_other,
        );
        ensure!(
            digest_f32(&gsr1) == digest_f32(&pr),
            "gs on one PE differs from the serial sweep"
        );
    }
    // E3 (uncoordinated, nondeterministic): only finiteness is checked
    let e3r1 = run(cx, LayoutMode::Async, 1)?;
    ensure!(
        e3r1.iter().all(|v| v.is_finite()),
        "e3: non-finite positions"
    );
    let all1 = gather(cx, &part, 2, &e2r1)?;
    let all3 = gather(cx, &part, 2, &e2r3)?;
    let allg = gather(cx, &part, 2, &gsr1)?;
    if let (Some(x1), Some(x3), Some(xg)) = (all1, all3, allg) {
        cx.digest("layout-e2-r1", digest_f32(&x1));
        cx.digest("layout-e2-r3", digest_f32(&x3));
        cx.digest("layout-gs-r1", digest_f32(&xg));
    }
    Ok(())
}

/// The serial mutual-reachability graph of all rows (the oracle of `mreach_graph_dist`).
fn serial_mreach(knn: &KnnRows, ms: usize) -> LocalCsr {
    let n = knn.rows.end;
    let core = core_distances(knn, ms);
    let a = knn_to_csr(knn);
    let at = transpose_local(&a, n);
    let mut g = merge_min(&a, &at).expect("merge");
    for r in 0..g.n_rows() {
        for e in g.row_range(r) {
            let c = g.indices[e] as usize;
            g.data[e] = g.data[e].max(core[r]).max(core[c]);
        }
    }
    g
}

/// HDBSCAN: the distributed mutual-reachability graph equals the serial one bitwise, the distributed Borůvka forest
/// equals the serial Kruskal forest (same edges, same order), the labels equal the serial extraction's, on a
/// connected kNN graph and on a disconnected one (spanning forest, `connected == false`).
fn t_hdbscan(cx: &mut Ctx) -> R {
    // (seed, clusters, separation, k, min_samples, min_cluster_size, expect connected)
    for (case, (seed, c, sep, k, ms, mcs, conn)) in [
        (3u64, 5usize, 6.0f64, 12usize, 6usize, 15usize, None),
        (4, 3, 200.0, 5, 4, 10, Some(false)),
    ]
    .into_iter()
    .enumerate()
    {
        let n = 900u64;
        let (x, _) = synth::gaussian_mixture(seed, 6, c, sep, 0..n);
        let knn = knn_bruteforce(&x, 6, 0..n, k);
        let part = Partition::equal(n, cx.np).map_err(e2s)?;
        let my = part.range(cx.me);
        let p = HdbscanParams {
            min_samples: ms,
            min_cluster_size: mcs,
        };
        let oracle = serial_mreach(&knn, ms);
        let mr = mreach_graph_dist(
            &cx.team,
            &knn_slice(&knn, my.clone()),
            &part,
            &p,
            1 << 16,
            1 << 16,
            None,
        )
        .map_err(e2s)?;
        same_csr(&mr.graph, &slice_rows(&oracle, my.clone()))
            .map_err(|e| format!("case {case} mreach: {e}"))?;
        let (want, trees) = msf_kruskal(&oracle);
        for (batch, msg) in [(1 << 16, 1 << 16), (3, 2)] {
            let opts = BoruvkaOpts {
                batch,
                max_per_message: msg,
                ..Default::default()
            };
            let f =
                boruvka_msf(&cx.team, &mut cx.comm, mr.graph.clone(), &part, &opts).map_err(e2s)?;
            ensure!(
                f.n_components == trees
                    && f.connected == (trees == 1)
                    && conn.is_none_or(|c| f.connected == c),
                "case {case}: {} components (oracle {trees}), connected {}",
                f.n_components,
                f.connected
            );
            if !f.connected && batch == 1 << 16 {
                // exact nearest-external bridging against the serial brute-force oracle
                let xl = &x[my.start as usize * 6..my.end as usize * 6];
                let br = bridge_exact(&mut cx.comm, xl, 6, &mr.core, &f.labels, &part, 1 << 24)
                    .map_err(e2s)?;
                let mut ds = DisjointSet::new(n as usize);
                for e in &want {
                    ds.union(e.0, e.1);
                }
                let tl: Vec<u64> = (0..n as u32).map(|i| ds.find(i) as u64).collect();
                let core = core_distances(&knn, ms);
                let mut wb = bridge_exact_serial(&x, 6, &core, &tl);
                let mut gb: Vec<(u32, u32, f32)> =
                    br.edges.iter().map(|e| (e.a, e.b, e.w)).collect();
                let ord = |e: &(u32, u32, f32)| (e.2.to_bits(), e.0, e.1);
                wb.sort_unstable_by_key(ord);
                gb.sort_unstable_by_key(ord);
                ensure!(
                    br.trees == trees
                        && gb.len() as u64 + 1 == trees
                        && gb.iter().map(ord).eq(wb.iter().map(ord)),
                    "case {case}: exact bridges differ from the oracle ({} vs {} edges, {} trees)",
                    gb.len(),
                    wb.len(),
                    br.trees
                );
                let w: Vec<f32> = gb.iter().map(|e| e.2).collect();
                cx.digest(
                    &format!("hdbscan-{case}-bridges"),
                    digest_u32(&gb.iter().flat_map(|e| [e.0, e.1]).collect::<Vec<u32>>())
                        ^ digest_f32(&w),
                );
            }
            let all = gather_edges_root(&cx.team, &part, &f.edges, 5).map_err(e2s)?;
            if let Some(all) = all {
                let got: Vec<(u32, u32, f32)> = all
                    .iter()
                    .map(|e| (e.a.min(e.b), e.a.max(e.b), e.w))
                    .collect();
                ensure!(
                    got.len() == want.len()
                        && got.iter().zip(&want).all(|(g, w)| g.0 == w.0
                            && g.1 == w.1
                            && g.2.to_bits() == w.2.to_bits()),
                    "case {case}: forest differs from Kruskal ({} vs {} edges)",
                    got.len(),
                    want.len()
                );
                let ed: Vec<(u32, u32, f64)> = got.iter().map(|e| (e.0, e.1, e.2 as f64)).collect();
                let xo = hdbscan_tree::extract(n as usize, ed, mcs);
                let (lab, k_sel, tr) = (xo.labels.clone(), xo.n_clusters, xo.trees);
                let wd: Vec<(u32, u32, f64)> =
                    want.iter().map(|e| (e.0, e.1, e.2 as f64)).collect();
                let x2 = hdbscan_tree::extract(n as usize, wd, mcs);
                ensure!(
                    lab == x2.labels && tr as u64 == trees,
                    "case {case}: labels differ"
                );
                ensure!(
                    xo.probabilities
                        .iter()
                        .zip(&lab)
                        .all(|(&p, &l)| (l < 0) == (p == 0.0) && (0.0..=1.0).contains(&p)),
                    "case {case}: membership strengths out of range"
                );
                ensure!(k_sel >= 2, "case {case}: {k_sel} clusters");
                if batch == 1 << 16 {
                    let w: Vec<f32> = got.iter().map(|e| e.2).collect();
                    let lu: Vec<u32> = lab.iter().map(|&l| l as u32).collect();
                    cx.digest(&format!("hdbscan-{case}-mst"), digest_f32(&w));
                    cx.digest(&format!("hdbscan-{case}-labels"), digest_u32(&lu));
                }
            }
        }
    }
    // reference ties (fast_hdbscan's Kruskal order on the kNN entries): forest equal to the keyed serial Kruskal
    {
        let n = 900u64;
        let (x, _) = synth::gaussian_mixture(3, 6, 5, 6.0, 0..n);
        let knn = knn_bruteforce(&x, 6, 0..n, 12);
        let part = Partition::equal(n, cx.np).map_err(e2s)?;
        let my = part.range(cx.me);
        let p = HdbscanParams {
            min_samples: 6,
            min_cluster_size: 15,
        };
        let id = KeyPerm::identity(n);
        // serial oracle
        let (a, ka) = knn_to_csr_keyed(&knn, &id).map_err(e2s)?;
        let at = transpose_local(&a, n);
        let km = keys_to_slots(&a, &ka, knn.k);
        let kt = transpose_local(&km, n);
        let kb = slots_to_keys(&kt, &id, knn.k);
        let (mut sg, sk) = merge_min_keyed(&a, &ka, &at, &kb).map_err(e2s)?;
        let core = core_distances(&knn, 6);
        for r in 0..sg.n_rows() {
            for e in sg.row_range(r) {
                let c = sg.indices[e] as usize;
                sg.data[e] = sg.data[e].max(core[r]).max(core[c]);
            }
        }
        let (mut want, _) = msf_kruskal_keyed(&sg, &sk);
        want.sort_unstable_by_key(|e| (e.0, e.1));
        let mr = mreach_graph_dist(
            &cx.team,
            &knn_slice(&knn, my),
            &part,
            &p,
            1 << 16,
            1 << 16,
            Some(&id),
        )
        .map_err(e2s)?;
        let f = boruvka_msf_keyed(
            &cx.team,
            &mut cx.comm,
            mr.graph,
            mr.keys,
            &part,
            &BoruvkaOpts::default(),
        )
        .map_err(e2s)?;
        if let Some(all) = gather_edges_root(&cx.team, &part, &f.edges, 7).map_err(e2s)? {
            let mut got: Vec<(u32, u32, f32)> = all
                .iter()
                .map(|e| (e.a.min(e.b), e.a.max(e.b), e.w))
                .collect();
            got.sort_unstable_by_key(|e| (e.0, e.1));
            ensure!(
                got.len() == want.len()
                    && got
                        .iter()
                        .zip(&want)
                        .all(|(g, w)| g.0 == w.0 && g.1 == w.1 && g.2.to_bits() == w.2.to_bits()),
                "keyed forest differs from keyed Kruskal"
            );
            let w: Vec<f32> = got.iter().map(|e| e.2).collect();
            cx.digest(
                "hdbscan-keyed-mst",
                digest_u32(&got.iter().flat_map(|e| [e.0, e.1]).collect::<Vec<u32>>())
                    ^ digest_f32(&w),
            );
        }
    }
    Ok(())
}

fn run(cx: &mut Ctx, c: &str) -> R {
    match c {
        "transpose" => t_transpose(cx),
        "fuzzy" => t_fuzzy(cx),
        "layout" => t_layout(cx),
        "hdbscan" => t_hdbscan(cx),
        c => Err(format!("unknown subcommand {c}")),
    }
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).take_while(|a| a != "--").collect();
    let threads: usize = std::env::var("LSEDA_THREADS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    let _ = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build_global();
    let world: LamellarWorld = lamellar::LamellarWorldBuilder::new().build();
    let team = world.team();
    let (me, np) = (world.my_pe(), world.num_pes());
    let comm = match TeamComm::new(&team) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("PE {me}: TeamComm: {e}");
            std::process::exit(2);
        }
    };
    let mut cx = Ctx { team, comm, me, np };
    let cmds: Vec<String> = match args.first().map(String::as_str) {
        None | Some("all") => ["transpose", "fuzzy", "layout", "hdbscan"]
            .map(String::from)
            .to_vec(),
        Some(_) => args.clone(),
    };
    let mut failed = false;
    for c in &cmds {
        let t0 = Instant::now();
        let r = run(&mut cx, c);
        if let Err(e) = &r {
            eprintln!("PE {me}: {c}: {e}");
        }
        let any = any_failed(&mut cx.comm, r.is_err()).unwrap_or(true);
        if me == 0 {
            println!(
                "{} {c} np={np} threads={threads} ({:.2}s)",
                if any { "FAIL" } else { "PASS" },
                t0.elapsed().as_secs_f64()
            );
        }
        failed |= any;
    }
    let _ = cx.comm.barrier();
    drop(cx);
    drop(world);
    if failed {
        std::process::exit(1);
    }
}
