//! `lseda-umap`: UMAP from a kNN graph on a Lamellar team, with a [`RunRecord`] per run.
//!
//! ```text
//! lseda-umap --knn-from KNN.npz --name NAME --out DIR [--data X.npy|IDX] [--mode e2|e2h|e2he|e1|gs|e3|ref] [--rounds R] [--attract double|sequential]
//!            [--epochs N] [--seed S] [--permute SEED|none] [--init random|PATH.npy] [--ab A,B]
//!            [--fuzzy-check FUZZY.npz] [--metrics S] [--write-emb] [--reps K] [--tag TAG]
//!            [--batch B] [--max-msg M]   -- <launcher options>
//! ```
//!
//! `KNN.npz` holds `indices` (n x k, original ids, self in column 0) and `dists` (as `baseline_umap.py` exports
//! them). Each PE reads its rows of the permuted ids. `--fuzzy-check` compares `sigma`, `rho` and the symmetric
//! graph with umap-learn's (`baseline_umap.py`'s `*-fuzzy.npz`) on PE 0. `--reps K` repeats the layout `K` times
//! from the same start (timings of every repetition are recorded; the outputs must be identical). The embedding
//! is written in original order (`--write-emb`), the record to `DIR/TAG.json`.
//!
//! Threads: `LSEDA_THREADS` (rayon threads per PE; default `LAMELLAR_THREADS`, else 1).

#![allow(clippy::manual_div_ceil)]

use lamellar::{LamellarTeam, LamellarWorld};
use lamellar_lseda::bench::{DatasetInfo, RunRecord, StageTimer, digest_f32, peak_rss_bytes};
use lamellar_lseda::collective::{gather_f64, gather_u64, sum_u64};
use lamellar_lseda::comm::Exchange;
use lamellar_lseda::data::{DenseFile, NpyArray, Perm, load_knn_rows, sha256_file, write_npy};
use lamellar_lseda::error::LsedaError;
use lamellar_lseda::metrics::{embedding_metrics, sample_queries};
use lamellar_lseda::umap::fit::{Init, fuzzy_graph_dist, init_positions, layout_setup};
use lamellar_lseda::umap::layout::dist::{DistLayoutOpts, optimize_dist};
use lamellar_lseda::umap::layout::serial_edge::optimize_edge_serial;
use lamellar_lseda::umap::{LayoutMode, UmapParams};
use lamellar_solvers::comm::{Comm, TeamComm, any_failed};
use lamellar_solvers::dist::{Halo, HaloOpts, HaloPlan};
use lamellar_solvers::layout::Partition;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

struct Args {
    knn: PathBuf,
    data: Option<PathBuf>,
    name: String,
    out: PathBuf,
    tag: String,
    mode: LayoutMode,
    rounds: u32,
    attract_seq: bool,
    serial_edge: bool,
    epochs: Option<u32>,
    seed: u64,
    permute: Option<u64>,
    init: Init,
    ab: Option<(f64, f64)>,
    fuzzy_check: Option<PathBuf>,
    metrics: usize,
    write_emb: bool,
    reps: usize,
    batch: usize,
    max_msg: usize,
}

fn parse(argv: &[String]) -> Result<Args, String> {
    let mut a = Args {
        knn: PathBuf::new(),
        data: None,
        name: "data".into(),
        out: PathBuf::from("."),
        tag: String::new(),
        mode: LayoutMode::OnDemand,
        rounds: 1,
        attract_seq: false,
        serial_edge: false,
        epochs: None,
        seed: 42,
        permute: Some(1),
        init: Init::Random,
        ab: None,
        fuzzy_check: None,
        metrics: 0,
        write_emb: false,
        reps: 1,
        batch: 1 << 16,
        max_msg: 1 << 16,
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
            "--data" => a.data = Some(val(i)?.into()),
            "--name" => a.name = val(i)?,
            "--out" => a.out = val(i)?.into(),
            "--tag" => a.tag = val(i)?,
            "--mode" => {
                let m = val(i)?;
                a.serial_edge = m == "ref";
                a.mode = match m.as_str() {
                    "e2" | "ref" => LayoutMode::OnDemand,
                    "e1" => LayoutMode::Replica,
                    "e2h" => LayoutMode::OnDemandHalo,
                    "e2he" => LayoutMode::OnDemandHaloElems,
                    "gs" => LayoutMode::Sweep,
                    "e3" => LayoutMode::Async,
                    m => return Err(format!("mode {m}: e2, e2h, e2he, e1, gs, e3 or ref")),
                }
            }
            "--attract" => {
                a.attract_seq = match val(i)?.as_str() {
                    "sequential" => true,
                    "double" => false,
                    _ => return Err("--attract double|sequential".into()),
                }
            }
            "--rounds" => a.rounds = val(i)?.parse().map_err(|_| "rounds")?,
            "--epochs" => a.epochs = Some(val(i)?.parse().map_err(|_| "epochs")?),
            "--seed" => a.seed = val(i)?.parse().map_err(|_| "seed")?,
            "--permute" => {
                let v = val(i)?;
                a.permute = if v == "none" {
                    None
                } else {
                    Some(v.parse().map_err(|_| "permute")?)
                };
            }
            "--init" => {
                let v = val(i)?;
                a.init = if v == "random" {
                    Init::Random
                } else {
                    Init::Given(v.into())
                };
            }
            "--ab" => {
                let v = val(i)?;
                let (x, y) = v.split_once(',').ok_or("--ab A,B")?;
                a.ab = Some((x.parse().map_err(|_| "ab")?, y.parse().map_err(|_| "ab")?));
            }
            "--fuzzy-check" => a.fuzzy_check = Some(val(i)?.into()),
            "--metrics" => a.metrics = val(i)?.parse().map_err(|_| "metrics")?,
            "--reps" => a.reps = val(i)?.parse().map_err(|_| "reps")?,
            "--batch" => a.batch = val(i)?.parse().map_err(|_| "batch")?,
            "--max-msg" => a.max_msg = val(i)?.parse().map_err(|_| "max-msg")?,
            "--write-emb" => {
                a.write_emb = true;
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
    if a.tag.is_empty() {
        a.tag = format!("{}-{}-r{}", a.name, a.mode.name(), a.rounds);
    }
    Ok(a)
}

/// Gather `w`-wide rows (new-id order) to PE 0 and reorder them to original ids.
fn gather_orig(
    team: &Arc<LamellarTeam>,
    part: &Partition,
    me: usize,
    perm: &Perm,
    w: usize,
    x: &[f32],
) -> Result<Option<Vec<f32>>, LsedaError> {
    let de = |e| LsedaError::Comm(format!("{e:?}"));
    let plan = HaloPlan::build(part, me, 0, 0, |_| Vec::new()).map_err(de)?;
    let mut h: Halo<f32> =
        Halo::new(team, part.clone(), plan, w, HaloOpts::default()).map_err(de)?;
    let all = h.gather_to_root(x).map_err(de)?;
    Ok(all.map(|v| {
        let n = part.n() as usize;
        let mut o = vec![0f32; n * w];
        for j in 0..n {
            let i = perm.invert(j as u64) as usize;
            o[i * w..(i + 1) * w].copy_from_slice(&v[j * w..(j + 1) * w]);
        }
        o
    }))
}

/// Compare sigma, rho and the symmetric graph with umap-learn's on PE 0 (collective: the graph travels to PE 0).
#[allow(clippy::too_many_arguments)]
fn fuzzy_check(
    team: &Arc<LamellarTeam>,
    part: &Partition,
    me: usize,
    perm: &Perm,
    sigmas: &[f32],
    rhos: &[f32],
    g: &lamellar_lseda::graph::LocalCsr,
    path: &Path,
    knn_path: &Path,
) -> Result<serde_json::Value, LsedaError> {
    let sr: Vec<f32> = sigmas
        .iter()
        .zip(rhos)
        .flat_map(|(&s, &r)| [s, r])
        .collect();
    let sr = gather_orig(team, part, me, perm, 2, &sr)?;
    let n = part.n();
    let mut offs = vec![0u64; part.np() + 1];
    for o in offs.iter_mut().skip(1) {
        *o = n;
    }
    let root = Partition::from_offsets(offs)?;
    let mut ex = Exchange::new(team, root, 1 << 16)?;
    for r in 0..g.n_rows() {
        let i = perm.invert(g.rows.start + r as u64);
        for e in g.row_range(r) {
            ex.push(i, perm.invert(g.indices[e] as u64) as u32, g.data[e])?;
        }
    }
    let batches = ex.finish();
    let Some(sr) = sr else { return Ok(json!(null)) };
    let mut ent: Vec<(u32, u32, f32)> = Vec::new();
    for b in batches {
        for k in 0..b.rows.len() {
            ent.push((b.rows[k], b.cols[k], b.vals[k]));
        }
    }
    ent.sort_unstable_by_key(|e| (e.0, e.1));
    let bs = NpyArray::open_npz(path, "sigmas")?.read_all_f32()?;
    let br = NpyArray::open_npz(path, "rhos")?.read_all_f32()?;
    let bp = NpyArray::open_npz(path, "indptr")?.read_all_i64()?;
    let bi = NpyArray::open_npz(path, "indices")?.read_all_i64()?;
    let bd = NpyArray::open_npz(path, "data")?.read_all_f32()?;
    // (bitwise equal, max abs, max rel over |ref| >= 1e-6, entries skipped); `skip_zero` skips reference entries
    // equal to 0 (umap-learn's layout setup zeroes pruned weights in place, in the array the export saved)
    let cmp = |ours: &mut dyn Iterator<Item = f32>,
               theirs: &[f32],
               skip_zero: bool|
     -> (usize, f64, f64, usize) {
        let (mut eq, mut abs, mut rel, mut skipped) = (0usize, 0f64, 0f64, 0usize);
        for (a, &b) in ours.zip(theirs) {
            if skip_zero && b == 0.0 {
                skipped += 1;
                continue;
            }
            if a.to_bits() == b.to_bits() {
                eq += 1;
            }
            let d = (a as f64 - b as f64).abs();
            abs = abs.max(d);
            if (b as f64).abs() >= 1e-6 {
                rel = rel.max(d / (b as f64).abs());
            }
        }
        (eq, abs, rel, skipped)
    };
    let (se, sa, srl, _) = cmp(&mut sr.iter().step_by(2).copied(), &bs, false);
    let (re, ra, rrl, _) = cmp(&mut sr.iter().skip(1).step_by(2).copied(), &br, false);
    // the bisection's own criterion |sum_j exp(-(d_ij - rho_i) / sigma_i) - log2 k| < 1e-5, evaluated in f64 at
    // our sigma and at the reference's (rho agrees), over the kNN distances of the input file
    let mut meet = [0u64; 3];
    let (res_ours, res_ref) = {
        let da = NpyArray::open_npz(knn_path, "dists")?;
        let k = da.row_len();
        let dists = da.read_all_f32()?;
        let target = (k as f64).log2();
        let psum = |row: &[f32], rho: f32, s: f32| -> f64 {
            row[1..]
                .iter()
                .map(|&d| {
                    let x = d as f64 - rho as f64;
                    if x > 0.0 {
                        (-(x / s as f64)).exp()
                    } else {
                        1.0
                    }
                })
                .sum()
        };
        // the same residual in the bisection's own arithmetic (f32 sum in row order, as `smooth_knn_row`)
        let psum32 = |row: &[f32], rho: f32, s: f32| -> f64 {
            let mut p: f32 = 0.0;
            for &dj in &row[1..] {
                let d = dj - rho;
                p += if d > 0.0 { (-(d / s)).exp() } else { 1.0 };
            }
            p as f64
        };
        let (mut a, mut b) = (0f64, 0f64);
        for i in 0..n as usize {
            let row = &dists[i * k..(i + 1) * k];
            let rho = br[i];
            a = a.max((psum(row, rho, sr[2 * i]) - target).abs());
            b = b.max((psum(row, rho, bs[i]) - target).abs());
            let ok_o = (psum32(row, rho, sr[2 * i]) - target).abs() < 1e-5;
            let ok_r = (psum32(row, rho, bs[i]) - target).abs() < 1e-5;
            meet[0] += ok_o as u64;
            meet[1] += ok_r as u64;
            // a row the reference solves to tolerance and ours does not
            meet[2] += (ok_r && !ok_o) as u64;
        }
        (a, b)
    };
    // graph: same pattern?
    let mut pattern_same = ent.len() == bi.len();
    let mut ours_indptr = vec![0i64; n as usize + 1];
    for e in &ent {
        ours_indptr[e.0 as usize + 1] += 1;
    }
    for i in 0..n as usize {
        ours_indptr[i + 1] += ours_indptr[i];
    }
    pattern_same &= ours_indptr == bp;
    if pattern_same {
        pattern_same = ent.iter().zip(&bi).all(|(e, &c)| e.1 as i64 == c);
    }
    let (ge, ga, grl, gz) = if pattern_same {
        cmp(&mut ent.iter().map(|e| e.2), &bd, true)
    } else {
        (0, f64::NAN, f64::NAN, 0)
    };
    Ok(json!({
        "n": n, "sigma_bitwise_equal": se, "sigma_max_abs": sa, "sigma_max_rel": srl,
        "rho_bitwise_equal": re, "rho_max_abs": ra, "rho_max_rel": rrl,
        "graph_nnz_ours": ent.len(), "graph_nnz_ref": bi.len(), "graph_pattern_identical": pattern_same,
        "graph_weights_bitwise_equal": ge, "graph_weight_max_abs": ga, "graph_weight_max_rel": grl,
        "graph_ref_zero_entries_skipped": gz,
        "bisection_residual_max_ours": res_ours, "bisection_residual_max_ref": res_ref,
        "pass_sigma_rel_1e-5": srl < 1e-5, "pass_graph_abs_1e-6": pattern_same && ga <= 1e-6,
        "bisection_f32_rows_meeting_tol_ours": meet[0], "bisection_f32_rows_meeting_tol_ref": meet[1],
        "bisection_f32_rows_ref_meets_ours_not": meet[2],
        "pass_restated": re == n as usize && pattern_same && meet[2] == 0 && ga <= 1e-5,
    }))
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
    let p = UmapParams {
        n_neighbors: knn.k,
        n_epochs: args.epochs,
        ab: args.ab,
        layout_mode: args.mode,
        rounds_per_epoch: args.rounds,
        attraction_sequential: args.attract_seq,
        seed: args.seed,
        ..Default::default()
    };
    comm.barrier()?;
    timer.stage("load_knn");
    let fz = fuzzy_graph_dist(team, comm, &knn, &part, &p, args.batch)?;
    drop(knn);
    timer.add("fuzzy_bandwidths_memberships", fz.seconds[0]);
    timer.add("transpose", fz.seconds[1]);
    timer.add("union_in_place", fz.seconds[2]);
    comm.barrier()?;
    timer.stage("fuzzy_total");
    let check = match &args.fuzzy_check {
        Some(path) => fuzzy_check(
            team, &part, me, &perm, &fz.sigmas, &fz.rhos, &fz.graph, path, &args.knn,
        )?,
        None => json!(null),
    };
    let tx = gather_u64(comm, fz.transpose.sent.bytes)?;
    let nnz_sym = {
        let mut v = [fz.graph.nnz() as u64, fz.nnz_directed as u64];
        sum_u64(comm, &mut v)?;
        v
    };
    timer.stage("fuzzy_check");
    let mut g = fz.graph;
    let setup0 = layout_setup(comm, &mut g, n, &p)?;
    timer.stage("layout_setup");
    let pos0 = init_positions(comm, &part, me, &perm, p.n_components, p.seed, &args.init)?;
    timer.stage("init");
    let opts = DistLayoutOpts {
        mode: p.layout_mode,
        rounds: p.rounds_per_epoch,
        max_per_message: args.max_msg,
    };
    let mut reps = Vec::new();
    let mut final_pos = Vec::new();
    for rep in 0..args.reps.max(1) {
        let mut sched = setup0.sched.clone();
        let mut pos = pos0.clone();
        comm.barrier()?;
        let t0 = Instant::now();
        let st = if args.serial_edge {
            // diagnostic: the reference's serial edge-ordered sweep (one PE, rows in original order)
            if np != 1 || args.permute.is_some() {
                return Err(LsedaError::InvalidArgument(
                    "--mode ref needs one PE and --permute none".into(),
                ));
            }
            optimize_edge_serial(
                &setup0.kernel,
                &g,
                &mut sched,
                &mut pos,
                setup0.n_epochs,
                p.learning_rate,
                p.move_other,
            )
        } else {
            optimize_dist(
                team,
                &part,
                &setup0.kernel,
                &g,
                &mut sched,
                &mut pos,
                setup0.n_epochs,
                p.learning_rate,
                opts,
            )?
        };
        comm.barrier()?;
        let wall = t0.elapsed().as_secs_f64();
        let tp = gather_f64(comm, st.t_plan)?;
        let tf = gather_f64(comm, st.t_fetch)?;
        let tc = gather_f64(comm, st.t_compute)?;
        let rows = gather_u64(comm, st.rows_fetched)?;
        let fmax = |v: &[f64]| v.iter().copied().fold(0.0, f64::max);
        let mut sorted = st.epoch_seconds.clone();
        sorted.sort_by(f64::total_cmp);
        let med = sorted.get(sorted.len() / 2).copied().unwrap_or(0.0);
        reps.push(json!({
            "rep": rep, "layout_seconds": wall, "epoch_seconds_median_pe0": med,
            "epoch_seconds_min_pe0": sorted.first(), "epoch_seconds_max_pe0": sorted.last(),
            "t_plan_max": fmax(&tp), "t_fetch_max": fmax(&tf), "t_compute_max": fmax(&tc),
            "t_compute_min": tc.iter().copied().fold(f64::MAX, f64::min),
            "rows_fetched_total": rows.iter().sum::<u64>(), "rows_fetched_max_pe": rows.iter().max(),
            "messages_pe0": st.messages, "bytes_pe0": st.bytes, "max_ghost_rows_pe0": st.max_ghost_rows,
            "attractive_pe0": st.attractive, "repulsive_pe0": st.repulsive,
            "digest_local_pe0": format!("{:016x}", digest_f32(&pos)),
        }));
        if me == 0 {
            println!(
                "LAYOUT rep={rep} wall={wall:.3}s epoch_median={med:.5}s plan={:.3} fetch={:.3} compute={:.3}",
                fmax(&tp),
                fmax(&tf),
                fmax(&tc)
            );
        }
        final_pos = pos;
    }
    timer.stage("layout_all_reps");
    let emb = gather_orig(team, &part, me, &perm, p.n_components, &final_pos)?;
    timer.stage("gather");
    let rss = gather_u64(comm, peak_rss_bytes())?;
    let stages = timer.finish(comm)?;
    if let Some(emb) = emb {
        let dg = digest_f32(&emb);
        println!(
            "DIGEST np={np} threads={threads} {}-embedding {dg:016x}",
            args.tag
        );
        std::fs::create_dir_all(&args.out).map_err(|e| LsedaError::Io(e.to_string()))?;
        if args.write_emb {
            write_npy(
                &args.out.join(format!("{}-emb.npy", args.tag)),
                &[n as usize, p.n_components],
                &emb,
            )?;
        }
        let mut rec = RunRecord::new("umap-from-knn", np, threads);
        let mut ds = DatasetInfo {
            name: args.name.clone(),
            path: args.knn.display().to_string(),
            n,
            ..Default::default()
        };
        ds.sha256 = sha256_file(&args.knn)?;
        let mut metrics = json!(null);
        if let Some(dp) = &args.data {
            let f = DenseFile::open(dp)?;
            ds.d = f.row_len() as u64;
            ds.path = format!("{} (kNN {})", dp.display(), args.knn.display());
            ds.sha256 = format!("data {} knn {}", sha256_file(dp)?, ds.sha256);
            if args.metrics > 0 {
                let t0 = Instant::now();
                let ids: Vec<u64> = (0..n).collect();
                let x = f.read_rows_f32(&ids)?;
                let q = sample_queries(n as usize, args.metrics);
                let kn = NpyArray::open_npz(&args.knn, "indices")?.read_all_i64()?;
                let m = embedding_metrics(
                    &x,
                    f.row_len(),
                    &emb,
                    p.n_components,
                    &q,
                    &[10, 15],
                    Some((&kn, ia.row_len())),
                );
                metrics = json!({"embedding": m, "seconds": t0.elapsed().as_secs_f64()});
                println!(
                    "METRICS {}",
                    serde_json::to_string(&metrics).unwrap_or_default()
                );
            }
        }
        rec.dataset = ds;
        rec.params = serde_json::to_value(&p).unwrap_or(json!(null));
        rec.init = match &args.init {
            Init::Random => format!(
                "random(seed {}, from original ids; P- and thread-independent)",
                p.seed
            ),
            Init::Given(pth) => format!("given({})", pth.display()),
        };
        rec.determinism = if args.serial_edge {
            "serial reference sweep (one PE, sequential): bitwise reproducible".into()
        } else if p.layout_mode == LayoutMode::Async {
            "nondeterministic (E3: uncoordinated remote reads and additions)".into()
        } else if p.layout_mode == LayoutMode::Sweep {
            "T1: bitwise at fixed P (sequential sweep per PE; no thread count enters)".into()
        } else if p.rounds_per_epoch == 1 {
            "T1+T2: bitwise across thread counts and PE counts (one round per epoch)".into()
        } else {
            "T1: bitwise across thread counts at fixed P".into()
        };
        rec.stages = stages;
        rec.peak_rss_per_pe = rss;
        rec.extra = json!({
            "permute": args.permute, "n_epochs": setup0.n_epochs, "a": setup0.kernel.a, "b": setup0.kernel.b,
            "w_max": setup0.w_max, "edges_before_prune": setup0.edges_total, "edges_after_prune": setup0.edges_kept,
            "nnz_symmetric": nnz_sym[0], "nnz_directed": nnz_sym[1], "transpose_bytes_per_pe": tx,
            "layout_reps": reps, "fuzzy_check": check, "batch": args.batch, "max_per_message": args.max_msg,
        });
        rec.metrics = metrics;
        rec.digests = json!({"embedding": format!("{dg:016x}")});
        rec.write(&args.out.join(format!("{}.json", args.tag)))?;
        println!(
            "RECORD {}",
            args.out.join(format!("{}.json", args.tag)).display()
        );
        if !check.is_null() {
            println!("FUZZY-CHECK {check}");
        }
    }
    Ok(())
}

#[lamellar::main]
fn main() {
    let argv: Vec<String> = std::env::args().skip(1).take_while(|a| a != "--").collect();
    let args = match parse(&argv) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("lseda-umap: {e}");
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
            "{} lseda-umap {}",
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
