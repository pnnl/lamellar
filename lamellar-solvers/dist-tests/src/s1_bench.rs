//! S1 eigensolver benchmark: the `k` smallest eigenpairs of the 7-point Dirichlet Laplacian on an
//! `nx x ny x nz` grid (row `(z ny + y) nx + x`, an even row layout over the PEs: the same matrix at every PE count,
//! for strong scaling; the exact eigenvalues `sum 4 sin^2(pi i / (2 (n + 1)))` check every run).
//!
//! ```text
//! solvers-dist s1-bench <chfsi|lobpcg|lanczos> <nx> <ny> <nz> <k> [reps] [tol]
//! ```
//!
//! The tolerance is absolute (default 1e-8). Prints one `S1BENCH` line per repetition (phase seconds, the maximum
//! over the PEs: products, orthonormalisation, Rayleigh-Ritz, preconditioner, verification, total; the deterministic
//! counts; the largest error against the exact eigenvalues; peak RSS, max over the PEs) and a `S1BENCH-SUMMARY` line
//! (min and median of the totals). Environment: `S1_RAYON_THREADS` (rayon pool per PE, default 1; `par` on above 1).
//!
//! With `LAMELLAR_SOLVERS_COMM_PROFILE=1` (the counters of `lamellar_solvers::comm::profile`), every repetition also
//! prints one `S1PROF` line per phase (all-reduce calls, words, barriers: PE 0's counts, checked equal on every PE;
//! seconds in the all-reduces, split into waiting for the other PEs and the rest, in `Comm::barrier`, and the phase's
//! exclusive wall time: mean and max over the PEs) and one `S1HIST` line per phase (calls per power-of-two bucket of
//! the words per call: `b:count`, bucket `b` holds `2^(b-1) <= words < 2^b`).

use lamellar_solvers::comm::{Comm, ReduceOp, TeamComm, check_agreement, profile};
use lamellar_solvers::eigen::{
    ChFsiOpts, EigOpts, LanczosOpts, LobpcgOpts, Method, Problem, ResidualTol, solve,
};
use lamellar_solvers::layout::Partition;
use lamellar_solvers::linear::OpProps;
use lamellar_solvers::sparse::{CsrMatrix, CsrOperator};
use std::time::Instant;

type R<T> = Result<T, String>;

fn e2s<E: std::fmt::Debug>(e: E) -> String {
    format!("{e:?}")
}

/// The `k` smallest eigenvalues of the Laplacian (from the 1-D ones; `k` per direction suffice).
fn exact(nx: u64, ny: u64, nz: u64, k: usize) -> Vec<f64> {
    let d = |n: u64| -> Vec<f64> {
        (1..=(k as u64).min(n))
            .map(|i| {
                let s = (std::f64::consts::PI * i as f64 / (2.0 * (n + 1) as f64)).sin();
                4.0 * s * s
            })
            .collect()
    };
    let (a, b, c) = (d(nx), d(ny), d(nz));
    let mut v = Vec::with_capacity(a.len() * b.len() * c.len());
    for &x in &a {
        for &y in &b {
            for &z in &c {
                v.push(x + y + z);
            }
        }
    }
    v.sort_by(f64::total_cmp);
    v.truncate(k);
    v
}

/// This process's peak resident set (VmHWM, MiB; 0 if unavailable).
fn peak_rss_mib() -> f64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmHWM:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse::<f64>().ok())
        })
        .map_or(0.0, |kb| kb / 1024.0)
}

/// The maximum over the PEs of non-negative values (by their bit patterns, which order like the values).
fn max_over(comm: &mut TeamComm, v: &[f64]) -> R<Vec<f64>> {
    let mut b: Vec<u64> = v.iter().map(|x| x.max(0.0).to_bits()).collect();
    comm.allreduce_u64(&mut b, ReduceOp::Max).map_err(e2s)?;
    Ok(b.into_iter().map(f64::from_bits).collect())
}

/// Print the `S1PROF` and `S1HIST` lines of one repetition (collective; every PE passes its own counters).
fn report_profile(comm: &mut TeamComm, tag: &str, prof: &profile::Profile) -> R<()> {
    let (me, np) = (comm.rank(), comm.size());
    let mut ph: Vec<&(&'static str, profile::PhaseProfile)> = prof.phases.iter().collect();
    ph.sort_by(|a, b| a.0.cmp(b.0));
    // the same phases, counts and histograms on every PE
    let mut ids: Vec<u64> = vec![ph.len() as u64];
    for (name, p) in &ph {
        ids.push(lamellar_solvers_dist_tests::digest_u64(
            &name.bytes().map(u64::from).collect::<Vec<_>>(),
        ));
        ids.extend([p.allreduces, p.elements, p.barriers, p.entries]);
        ids.extend(p.hist);
    }
    let mut nid = [ids.len() as u64];
    comm.allreduce_u64(&mut nid, ReduceOp::Max).map_err(e2s)?;
    let same_len = nid[0] == ids.len() as u64;
    let mut ok = [u64::from(!same_len)];
    comm.allreduce_u64(&mut ok, ReduceOp::Or).map_err(e2s)?;
    if ok[0] != 0 {
        return Err("S1PROF: the PEs saw different phases".into());
    }
    check_agreement(comm, &ids).map_err(|e| format!("S1PROF: counts differ between PEs: {e:?}"))?;
    let times: Vec<f64> = ph
        .iter()
        .flat_map(|(_, p)| {
            [
                p.t_allreduce,
                p.t_ar_barrier,
                p.t_ar_fetch,
                p.t_barrier,
                p.wall,
            ]
        })
        .collect();
    let mx = max_over(comm, &times)?;
    let mut sm = times.clone();
    comm.allreduce_sum(&mut sm).map_err(e2s)?;
    if me == 0 {
        for (i, (name, p)) in ph.iter().enumerate() {
            let m = |j: usize| sm[5 * i + j] / np as f64;
            let x = |j: usize| mx[5 * i + j];
            println!(
                "S1PROF {tag} phase={name} entries={} ar={} words={} barriers={} t_ar_mean={:.4} t_ar_max={:.4} \
                 t_sync_mean={:.4} t_rest_mean={:.4} t_bar_mean={:.4} wall_mean={:.4} wall_max={:.4}",
                p.entries,
                p.allreduces,
                p.elements,
                p.barriers,
                m(0),
                x(0),
                m(1),
                m(2),
                m(3),
                m(4),
                x(4)
            );
            let h: Vec<String> = p
                .hist
                .iter()
                .enumerate()
                .filter(|(_, c)| **c > 0)
                .map(|(b, c)| format!("{b}:{c}"))
                .collect();
            println!("S1HIST {tag} phase={name} hist={}", h.join(","));
        }
    }
    Ok(())
}

/// This PE's rows of the Laplacian (global column indices).
fn rows(nx: u64, ny: u64, nz: u64, r: std::ops::Range<u64>) -> R<CsrMatrix<f64>> {
    let n = nx * ny * nz;
    let lo = r.start;
    let mut t: Vec<(u32, u32, f64)> = Vec::with_capacity(7 * (r.end - r.start) as usize);
    for g in r.clone() {
        let (x, y, z) = (g % nx, (g / nx) % ny, g / (nx * ny));
        let i = (g - lo) as u32;
        t.push((i, g as u32, 6.0));
        let mut nb = |c: u64| t.push((i, c as u32, -1.0));
        if x > 0 {
            nb(g - 1);
        }
        if x + 1 < nx {
            nb(g + 1);
        }
        if y > 0 {
            nb(g - nx);
        }
        if y + 1 < ny {
            nb(g + nx);
        }
        if z > 0 {
            nb(g - nx * ny);
        }
        if z + 1 < nz {
            nb(g + nx * ny);
        }
    }
    CsrMatrix::from_triplets(
        (r.end - r.start) as usize,
        n as usize,
        t,
        |a, b| a + b,
        |v| v == 0.0,
    )
    .map_err(e2s)
}

pub fn run(comm: &mut TeamComm, args: &[String]) -> R<()> {
    let method = args.first().map(String::as_str).unwrap_or("chfsi");
    let num = |i: usize, what: &str| -> R<u64> {
        args.get(i)
            .and_then(|s| s.parse().ok())
            .ok_or(format!("needs {what}"))
    };
    let (nx, ny, nz) = (num(1, "nx")?, num(2, "ny")?, num(3, "nz")?);
    let k = num(4, "k")? as usize;
    let reps = args.get(5).and_then(|s| s.parse().ok()).unwrap_or(3usize);
    let tol: f64 = args.get(6).and_then(|s| s.parse().ok()).unwrap_or(1e-8);
    let n = nx * ny * nz;
    if n > u32::MAX as u64 {
        return Err("grid too large for u32 columns".into());
    }
    let threads: usize = std::env::var("S1_RAYON_THREADS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build_global()
        .map_err(e2s)?;
    let m = match method {
        "chfsi" => Method::ChFsi(ChFsiOpts::new()),
        "lobpcg" => Method::Lobpcg(
            LobpcgOpts::new().with_fused(std::env::var("S1_LOBPCG_FUSED").is_ok_and(|v| v == "1")),
        ),
        "lanczos" => Method::Lanczos(LanczosOpts::new()),
        m => return Err(format!("method {m}: chfsi, lobpcg or lanczos")),
    };
    let (me, np) = (comm.rank(), comm.size());
    let part = Partition::equal(n, np).map_err(e2s)?;
    let la = rows(nx, ny, nz, part.range(me))?;
    let herm = OpProps::GENERAL.with_hermitian(true);
    let mut a =
        CsrOperator::from_local_rows(comm, part.clone(), part, la, herm, 64).map_err(e2s)?;
    let opts = EigOpts::new(k, ResidualTol::Absolute(tol))
        .with_method(m)
        .with_par(threads > 1);
    let want = exact(nx, ny, nz, k);
    let mut totals = Vec::new();
    for rep in 0..reps {
        comm.barrier().map_err(e2s)?;
        profile::reset();
        let ph = profile::enter("solve");
        let t0 = Instant::now();
        let out = solve(comm, &mut Problem::standard(&mut a), &opts).map_err(e2s)?;
        let wall = t0.elapsed().as_secs_f64();
        drop(ph);
        let prof = profile::take();
        let tm = &out.stats.timings;
        let ph = max_over(
            comm,
            &[
                tm.spmm,
                tm.orth,
                tm.rr,
                tm.precond,
                tm.verify,
                tm.total,
                wall,
                peak_rss_mib(),
            ],
        )?;
        let err = out
            .result
            .values
            .iter()
            .zip(&want)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f64, f64::max);
        let ct = &out.stats.counts;
        totals.push(ph[6]);
        if me == 0 {
            println!(
                "S1BENCH method={method} np={np} threads={threads} n={n} grid={nx}x{ny}x{nz} k={k} rep={rep} \
                 wall={:.3} spmm={:.3} orth={:.3} rr={:.3} precond={:.3} verify={:.3} total={:.3} \
                 iters={} matvecs={} restarts={} block={} max_err={err:.2e} max_res={:.2e} rss_mib={:.0}",
                ph[6],
                ph[0],
                ph[1],
                ph[2],
                ph[3],
                ph[4],
                ph[5],
                ct.iterations,
                ct.products_a,
                ct.restarts,
                ct.block,
                ct.max_residual,
                ph[7]
            );
        }
        if profile::enabled() {
            report_profile(
                comm,
                &format!(
                    "method={method} np={np} n={n} k={k} rep={rep} iters={}",
                    ct.iterations
                ),
                &prof,
            )?;
        }
        if err > 1e3 * tol {
            return Err(format!("eigenvalue error {err:.2e} above 1e3 tol"));
        }
    }
    let mut s = totals.clone();
    s.sort_by(f64::total_cmp);
    if me == 0 && !s.is_empty() {
        println!(
            "S1BENCH-SUMMARY method={method} np={np} n={n} k={k} min={:.3} median={:.3}",
            s[0],
            s[s.len() / 2]
        );
    }
    Ok(())
}
