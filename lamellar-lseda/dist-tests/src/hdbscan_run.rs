//! `lseda-hdbscan`: HDBSCAN from a kNN graph on a Lamellar team, with a [`RunRecord`] per run.
//!
//! ```text
//! lseda-hdbscan --knn-from KNN.npz --name NAME --out DIR [--min-samples M] [--min-cluster-size C]
//!               [--permute SEED|none] [--ties ref|minmax] [--bridge inf|exact --data X.npy [--bridge-max V]]
//!               [--reps K] [--tag TAG] [--batch B] [--max-msg M] [--write] -- <launcher options>
//! ```
//!
//! `--bridge inf` (default) joins the trees of a disconnected kNN graph with `+inf` edges, as fast_hdbscan does;
//! `--bridge exact` joins them by their exact lightest mutual-reachability edges over all pairs of points
//! (`hdbscan::fit::bridge_exact`, brute force from the points outside the largest tree; `X.npy` holds the n x d
//! points in original order; at most `V` source values per round, default 2^24).
//!
//! `KNN.npz` holds `indices` (n x k, original ids, self in column 0) and `dists`, as for `lseda-umap`. Each PE reads
//! its rows of the permuted ids; the forest is computed on permuted ids and mapped back to original ids on PE 0,
//! where the extraction runs. `--reps K` repeats the Borůvka stage (from the same graph) `K` times. `--write` writes
//! `TAG-mst.npy` (forest edges `a, b, w` in original ids, f64, sorted by `(w, min, max)`), `TAG-labels.npy` (int64)
//! and `TAG-prob.npy` (membership strengths, f32). The record goes to `DIR/TAG.json`.
//!
//! `--ties ref` (the default) orders equal weights as fast_hdbscan's Kruskal pass does (the first directed kNN
//! entry, `(row, slot)` on original ids, as a u64 key) and orients each forest edge from that entry's row; `minmax`
//! orders them by `(min, max)` of the stored ids (cheaper: no key transpose).
//!
//! Threads: `LSEDA_THREADS` (rayon threads per PE; default `LAMELLAR_THREADS`, else 1).

#![allow(clippy::manual_div_ceil)]

use lamellar::{LamellarTeam, LamellarWorld};
use lamellar_lseda::bench::{
    DatasetInfo, RunRecord, StageTimer, digest_f32, digest_u32, peak_rss_bytes,
};
use lamellar_lseda::collective::{gather_f64, gather_u64, sum_u64};
use lamellar_lseda::data::{
    DenseFile, DistPoints, NpyArray, Perm, load_knn_rows, sha256_file, write_npy,
};
use lamellar_lseda::error::LsedaError;
use lamellar_lseda::graph::boruvka::BoruvkaOpts;
use lamellar_lseda::hdbscan::fit::{
    bridge_exact, forest_dist, gather_edges_root, mreach_graph_dist, orient_ref,
};
use lamellar_lseda::hdbscan::{HdbscanParams, forest_weight, tree};
use lamellar_solvers::comm::{Comm, TeamComm, any_failed};
use lamellar_solvers::layout::Partition;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

struct Args {
    knn: PathBuf,
    name: String,
    out: PathBuf,
    tag: String,
    params: HdbscanParams,
    permute: Option<u64>,
    reps: usize,
    batch: usize,
    max_msg: usize,
    write: bool,
    ref_ties: bool,
    data: Option<PathBuf>,
    bridge_exact: bool,
    bridge_max: usize,
}

fn parse(argv: &[String]) -> Result<Args, String> {
    let mut a = Args {
        knn: PathBuf::new(),
        name: "data".into(),
        out: PathBuf::from("."),
        tag: String::new(),
        params: HdbscanParams::default(),
        permute: Some(1),
        reps: 1,
        batch: 1 << 16,
        max_msg: 1 << 16,
        write: false,
        ref_ties: true,
        data: None,
        bridge_exact: false,
        bridge_max: 1 << 24,
    };
    let mut i = 0;
    let val = |i: usize| {
        argv.get(i + 1)
            .cloned()
            .ok_or(format!("{} needs a value", argv[i]))
    };
    while i < argv.len() {
        match argv[i].as_str() {
            "--knn-from" => a.knn = val(i)?.into(),
            "--name" => a.name = val(i)?,
            "--out" => a.out = val(i)?.into(),
            "--tag" => a.tag = val(i)?,
            "--min-samples" => a.params.min_samples = val(i)?.parse().map_err(|_| "min-samples")?,
            "--min-cluster-size" => {
                a.params.min_cluster_size = val(i)?.parse().map_err(|_| "min-cluster-size")?
            }
            "--permute" => {
                let v = val(i)?;
                a.permute = if v == "none" {
                    None
                } else {
                    Some(v.parse().map_err(|_| "permute")?)
                };
            }
            "--ties" => {
                a.ref_ties = match val(i)?.as_str() {
                    "ref" => true,
                    "minmax" => false,
                    _ => return Err("--ties ref|minmax".into()),
                }
            }
            "--bridge" => {
                a.bridge_exact = match val(i)?.as_str() {
                    "exact" => true,
                    "inf" => false,
                    _ => return Err("--bridge inf|exact".into()),
                }
            }
            "--data" => a.data = Some(val(i)?.into()),
            "--bridge-max" => a.bridge_max = val(i)?.parse().map_err(|_| "bridge-max")?,
            "--reps" => a.reps = val(i)?.parse().map_err(|_| "reps")?,
            "--batch" => a.batch = val(i)?.parse().map_err(|_| "batch")?,
            "--max-msg" => a.max_msg = val(i)?.parse().map_err(|_| "max-msg")?,
            "--write" => {
                a.write = true;
                i += 1;
                continue;
            }
            x => return Err(format!("unknown argument {x}")),
        }
        i += 2;
    }
    if a.knn.as_os_str().is_empty() {
        return Err("--knn-from is required".into());
    }
    if a.bridge_exact && a.data.is_none() {
        return Err("--bridge exact needs --data".into());
    }
    if a.params.min_cluster_size < 2 {
        return Err("--min-cluster-size must be at least 2".into());
    }
    if a.tag.is_empty() {
        a.tag = format!(
            "{}-hdbscan-ms{}-mcs{}",
            a.name, a.params.min_samples, a.params.min_cluster_size
        );
    }
    Ok(a)
}

fn real_main(
    team: &Arc<LamellarTeam>,
    comm: &mut TeamComm,
    args: &Args,
    threads: usize,
) -> Result<(), LsedaError> {
    let (me, np) = (comm.rank(), comm.size());
    let mut timer = StageTimer::new();
    let ia = NpyArray::open_npz(&args.knn, "indices")?;
    let n = ia.rows() as u64;
    let perm = match args.permute {
        Some(s) => Perm::new(n, s),
        None => Perm::identity(n),
    };
    let part = Partition::equal(n, np)?;
    let knn = load_knn_rows(&args.knn, &part, me, &perm)?;
    if knn.k < args.params.min_samples {
        return Err(LsedaError::InvalidArgument(format!(
            "k = {} < min_samples = {}",
            knn.k, args.params.min_samples
        )));
    }
    comm.barrier()?;
    timer.stage("load_knn");
    let kk = knn.k as u64;
    let mr = mreach_graph_dist(
        team,
        &knn,
        &part,
        &args.params,
        args.batch,
        args.max_msg,
        args.ref_ties.then_some(&perm),
    )?;
    drop(knn);
    timer.add("core_and_knn_matrix", mr.seconds[0]);
    timer.add("transpose_and_merge", mr.seconds[1]);
    timer.add("core_fetch_and_weights", mr.seconds[2]);
    comm.barrier()?;
    timer.stage("mreach_total");
    let mut nnz = [mr.graph.nnz() as u64, mr.nnz_directed];
    sum_u64(comm, &mut nnz)?;
    let opts = BoruvkaOpts {
        batch: args.batch,
        max_per_message: args.max_msg,
        ..Default::default()
    };
    let mut reps = Vec::new();
    let mut forest = None;
    for rep in 0..args.reps.max(1) {
        let g = mr.graph.clone();
        comm.barrier()?;
        let t0 = Instant::now();
        let f = forest_dist(team, comm, g, mr.keys.clone(), &part, &opts)?;
        comm.barrier()?;
        let wall = t0.elapsed().as_secs_f64();
        let s = &f.stats;
        let fmax = |v: Vec<f64>| v.into_iter().fold(0.0, f64::max);
        let tf = fmax(gather_f64(comm, s.t_fetch)?);
        let tsc = fmax(gather_f64(comm, s.t_scan)?);
        let tex = fmax(gather_f64(comm, s.t_exchange)?);
        let th = fmax(gather_f64(comm, s.t_hook)?);
        let tj = fmax(gather_f64(comm, s.t_jump)?);
        let tr = fmax(gather_f64(comm, s.t_relabel)?);
        let lf = gather_u64(comm, s.labels_fetched)?;
        if me == 0 {
            println!(
                "BORUVKA rep={rep} wall={wall:.3}s rounds={} jump_rounds={} components={} fetch={tf:.3} scan={tsc:.3} \
                 exchange={tex:.3} hook={th:.3} jump={tj:.3} relabel={tr:.3}",
                s.rounds, s.jump_rounds, f.n_components
            );
        }
        reps.push(json!({
            "rep": rep, "boruvka_seconds": wall, "rounds": s.rounds, "jump_rounds": s.jump_rounds,
            "components_per_round": s.components_per_round, "t_fetch_max": tf, "t_scan_max": tsc,
            "t_exchange_max": tex, "t_hook_max": th, "t_jump_max": tj, "t_relabel_max": tr,
            "labels_fetched_total": lf.iter().sum::<u64>(), "labels_fetched_max_pe": lf.iter().max(),
            "candidates_sent_pe0": s.candidates_sent, "messages_pe0": s.messages,
            "edges_scanned_pe0": s.edges_scanned, "round_seconds_pe0": s.round_seconds,
        }));
        forest = Some(f);
    }
    timer.stage("boruvka_all_reps");
    let mut f = forest.ok_or_else(|| LsedaError::Comm("no forest".into()))?;
    let mut bridge_info = json!(null);
    let bridges = if args.bridge_exact && !f.connected {
        let file = DenseFile::open(args.data.as_ref().expect("checked"))?;
        if file.rows() as u64 != n {
            return Err(LsedaError::InvalidArgument(format!(
                "--data has {} rows, the kNN graph {n}",
                file.rows()
            )));
        }
        let pts = DistPoints::load(&file, np, me, perm)?;
        comm.barrier()?;
        timer.stage("load_points");
        let t0 = Instant::now();
        let b = bridge_exact(
            comm,
            &pts.local,
            pts.d,
            &mr.core,
            &f.labels,
            &part,
            args.bridge_max,
        )?;
        comm.barrier()?;
        let bs = t0.elapsed().as_secs_f64();
        timer.stage("bridge_exact");
        if me == 0 {
            println!(
                "BRIDGE exact trees={} rounds={} sources={} edges={} wall={bs:.3}s",
                b.trees,
                b.rounds,
                b.sources,
                b.edges.len()
            );
        }
        bridge_info = json!({"trees": b.trees, "rounds": b.rounds, "sources": b.sources,
            "edges": b.edges.len(), "seconds": bs});
        b.edges
    } else {
        Vec::new()
    };
    if args.ref_ties {
        orient_ref(&mut f.edges, &perm, kk as usize);
    }
    let all = gather_edges_root(team, &part, &f.edges, args.batch)?;
    timer.stage("gather_forest");
    let mut extract_s = 0.0;
    let mut out = None;
    if let Some(all) = all {
        let t0 = Instant::now();
        // original ids; with reference ties the edges were oriented from their kNN entry's row (`orient_ref`)
        let orig = |e: &lamellar_lseda::graph::boruvka::MsfEdge, keep: bool| {
            let (a, b) = (
                perm.invert(e.a as u64) as u32,
                perm.invert(e.b as u64) as u32,
            );
            if keep {
                (a, b, e.w as f64)
            } else {
                (a.min(b), a.max(b), e.w as f64)
            }
        };
        let mut ed: Vec<(u32, u32, f64)> = all.iter().map(|e| orig(e, args.ref_ties)).collect();
        ed.extend(bridges.iter().map(|e| orig(e, false)));
        let x = tree::extract(n as usize, ed.clone(), args.params.min_cluster_size);
        extract_s = t0.elapsed().as_secs_f64();
        out = Some((ed, x));
    }
    timer.add("extract_pe0", extract_s);
    let rss = gather_u64(comm, peak_rss_bytes())?;
    let stages = timer.finish(comm)?;
    if let Some((ed, x)) = out {
        let (lab, k_sel, trees) = (&x.labels, x.n_clusters, x.trees);
        let mut ws: Vec<f64> = ed.iter().map(|e| e.2).collect();
        let weight = forest_weight(&mut ws);
        let w32: Vec<f32> = ed.iter().map(|e| e.2 as f32).collect();
        let lu: Vec<u32> = lab.iter().map(|&l| l as u32).collect();
        let (dw, dl, dp) = (
            digest_f32(&w32),
            digest_u32(&lu),
            digest_f32(&x.probabilities),
        );
        let noise = lab.iter().filter(|&&l| l < 0).count();
        println!(
            "HDBSCAN tag={} n={n} edges={} weight={weight:.9e} components={} trees={trees} clusters={k_sel} noise={noise}",
            args.tag,
            ed.len(),
            f.n_components
        );
        println!(
            "DIGEST np={np} threads={threads} {}-mst {dw:016x}",
            args.tag
        );
        println!(
            "DIGEST np={np} threads={threads} {}-labels {dl:016x}",
            args.tag
        );
        println!(
            "DIGEST np={np} threads={threads} {}-prob {dp:016x}",
            args.tag
        );
        std::fs::create_dir_all(&args.out).map_err(|e| LsedaError::Io(e.to_string()))?;
        if args.write {
            let flat: Vec<f64> = ed
                .iter()
                .flat_map(|e| [e.0 as f64, e.1 as f64, e.2])
                .collect();
            write_npy(
                &args.out.join(format!("{}-mst.npy", args.tag)),
                &[ed.len(), 3],
                &flat,
            )?;
            let l64: Vec<i64> = lab.iter().map(|&l| l as i64).collect();
            write_npy(
                &args.out.join(format!("{}-labels.npy", args.tag)),
                &[n as usize],
                &l64,
            )?;
            write_npy(
                &args.out.join(format!("{}-prob.npy", args.tag)),
                &[n as usize],
                &x.probabilities,
            )?;
        }
        let mut rec = RunRecord::new("hdbscan-from-knn", np, threads);
        rec.dataset = DatasetInfo {
            name: args.name.clone(),
            path: args.knn.display().to_string(),
            n,
            sha256: sha256_file(&args.knn)?,
            ..Default::default()
        };
        rec.params = serde_json::to_value(&args.params).unwrap_or(json!(null));
        rec.init = "none".into();
        rec.determinism =
            if args.ref_ties {
                "T1+T2: forest, labels and membership strengths bitwise across thread and PE counts and \
                 permutations (strict edge order (w, key), key = original row * k + slot)"
            } else {
                "T1+T2 for a given permutation: forest and labels bitwise across thread and PE counts \
                 (strict edge order (w, min, max) on permuted ids)"
            }
            .into();
        rec.stages = stages;
        rec.peak_rss_per_pe = rss;
        rec.extra = json!({
            "permute": args.permute, "ties": if args.ref_ties { "ref" } else { "minmax" },
            "bridge": if args.bridge_exact { "exact" } else { "inf" }, "bridge_exact": bridge_info, "nnz_mreach_symmetric": nnz[0], "nnz_knn_directed": nnz[1],
            "forest_edges": ed.len(), "n_components": f.n_components, "connected": f.connected,
            "boruvka_reps": reps, "batch": args.batch, "max_per_message": args.max_msg,
            "transpose_bytes_pe0": mr.transpose_bytes,
        });
        rec.metrics = json!({
            "mst_weight": weight, "clusters": k_sel, "noise": noise, "trees": trees,
            "condensed_rows": x.condensed_rows,
        });
        rec.digests = json!({"mst_weights": format!("{dw:016x}"), "labels": format!("{dl:016x}"),
            "probabilities": format!("{dp:016x}")});
        let path = args.out.join(format!("{}.json", args.tag));
        rec.write(&path)?;
        println!("RECORD {}", path.display());
    }
    Ok(())
}

#[lamellar::main]
fn main() {
    let argv: Vec<String> = std::env::args().skip(1).take_while(|a| a != "--").collect();
    let args = match parse(&argv) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("lseda-hdbscan: {e}");
            std::process::exit(2);
        }
    };
    let threads: usize = std::env::var("LSEDA_THREADS")
        .ok()
        .or_else(|| std::env::var("LAMELLAR_THREADS").ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    let _ = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build_global();
    let world: LamellarWorld = lamellar::LamellarWorldBuilder::new().build();
    let team = world.team();
    let me = world.my_pe();
    let mut comm = match TeamComm::new(&team) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("PE {me}: TeamComm: {e}");
            std::process::exit(2);
        }
    };
    let r = real_main(&team, &mut comm, &args, threads);
    if let Err(e) = &r {
        eprintln!("PE {me}: {e}");
    }
    let failed = any_failed(&mut comm, r.is_err()).unwrap_or(true);
    if me == 0 {
        println!(
            "{} lseda-hdbscan {}",
            if failed { "FAIL" } else { "PASS" },
            args.tag
        );
    }
    // drop order: library objects and the team before the world (the world's drop waits for every team handle)
    drop(comm);
    drop(team);
    drop(world);
    if failed {
        std::process::exit(1);
    }
}
