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

use lamellar_solvers::comm::{Comm, ReduceOp, TeamComm};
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
        "lobpcg" => Method::Lobpcg(LobpcgOpts::new()),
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
        let t0 = Instant::now();
        let out = solve(comm, &mut Problem::standard(&mut a), &opts).map_err(e2s)?;
        let wall = t0.elapsed().as_secs_f64();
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
