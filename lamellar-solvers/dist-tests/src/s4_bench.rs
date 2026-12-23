//! TSQR benchmark: weak or strong scaling of `tsqr` + `form_q` (+ the small SVD) on a synthetic matrix whose entries
//! depend only on the global index (the same matrix at every PE count).
//!
//! ```text
//! solvers-dist s4-bench <weak|strong> <rows: per PE (weak) or global (strong)> <n> <r|c> <reps> [factors|inplace]
//! ```
//!
//! `factors`: `tsqr` + `form_q` (two blocks per PE: the reflectors and Q); `inplace`: `tsqr_inplace` (one block).
//! Prints one `S4BENCH` line per repetition (phase seconds: the maximum over the PEs; leaves, local tree, gather,
//! PE-level tree, form_q, svd, total; the peak RSS of the PE processes, max over the PEs) and a `S4BENCH-SUMMARY`
//! line (min and median of the totals, GF/s by the standard counts, peak RSS and the size of one block). Checks
//! `||Q^H Q - I||_F` on the first repetition.

use lamellar_solvers::c64;
use lamellar_solvers::comm::Comm;
use lamellar_solvers::dense::{SvdOpts, svd};
use lamellar_solvers::scalar::Scalar;
use lamellar_solvers::tsqr::{DistTallMat, TsqrOpts, tsqr, tsqr_inplace};
use lamellar_solvers_dist_tests::mix;
use std::time::Instant;

fn entry<S: Scalar>(g: u64) -> S {
    let a = mix(0x54_5351 ^ mix(g));
    let b = mix(a);
    let f = |h: u64| (h >> 11) as f64 / (1u64 << 53) as f64 - 0.5;
    S::from_parts(f(a), f(b))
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

#[allow(clippy::too_many_arguments)]
fn bench<S: Scalar, C: Comm>(
    comm: &mut C,
    mode: &str,
    rows: u64,
    n: usize,
    reps: usize,
    variant: &str,
) -> Result<(), String> {
    let (me, np) = (comm.rank(), comm.size());
    let m = if mode == "weak" {
        rows * np as u64
    } else {
        rows
    };
    let (lo, hi) = (me as u64 * m / np as u64, (me as u64 + 1) * m / np as u64);
    // regenerated for every repetition (outside the timed region): no second copy of the block is kept
    let gen_block = || -> Vec<S> {
        (lo..hi)
            .flat_map(|i| (0..n as u64).map(move |j| entry::<S>(i * n as u64 + j)))
            .collect()
    };
    let threads: usize = std::env::var("S4_RAYON_THREADS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    // the global pool (the communicator is not Send, so `install` on a local pool is not an option)
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build_global()
        .map_err(|e| e.to_string())?;
    let opts = TsqrOpts::new().with_par(threads > 1);
    let mut totals = Vec::new();
    let mut rss_max = 0.0f64;
    let flops = {
        let (mf, nf) = (m as f64, n as f64);
        let c = if S::IS_REAL { 1.0 } else { 4.0 };
        2.0 * c * (2.0 * mf * nf * nf - 2.0 / 3.0 * nf * nf * nf)
    };
    for rep in 0..=reps {
        comm.barrier().map_err(|e| e.to_string())?;
        let mut a =
            DistTallMat::from_local(m, lo..hi, n, gen_block()).map_err(|e| e.to_string())?;
        comm.barrier().map_err(|e| e.to_string())?;
        let t0 = Instant::now();
        // factors: tsqr (reflectors in A's storage) + form_q (a second block); inplace: Q overwrites A
        let (r, stats, q, tq) = if variant == "inplace" {
            let out = tsqr_inplace(comm, &mut a, &opts).map_err(|e| e.to_string())?;
            let tq = out.stats.timings.form_q;
            (out.result, out.stats, a.into_local(), tq)
        } else {
            let out = tsqr(comm, a, &opts).map_err(|e| e.to_string())?;
            let t1 = Instant::now();
            let q = out.result.form_q().map_err(|e| e.to_string())?;
            let tq = t1.elapsed().as_secs_f64();
            (out.result.r().clone(), out.stats, q.into_local(), tq)
        };
        let t2 = Instant::now();
        let sv =
            svd(r.as_ref(), &SvdOpts::new().with_compute_u(false)).map_err(|e| e.to_string())?;
        let tsvd = t2.elapsed().as_secs_f64();
        let total = t0.elapsed().as_secs_f64();
        let tm = &stats.timings;
        // the maximum over the PEs of every phase: all-reduce of a P-slot buffer per phase
        let ph = [
            tm.leaves,
            tm.local_tree,
            tm.gather,
            tm.tree,
            tq,
            tsvd,
            total,
            peak_rss_mib(),
        ];
        let mut buf = vec![0.0f64; ph.len() * np];
        for (k, v) in ph.iter().enumerate() {
            buf[k * np + me] = *v;
        }
        comm.allreduce_sum(&mut buf).map_err(|e| e.to_string())?;
        let mx: Vec<f64> = (0..ph.len())
            .map(|k| {
                buf[k * np..(k + 1) * np]
                    .iter()
                    .fold(0.0f64, |a, b| a.max(*b))
            })
            .collect();
        let mut orth = f64::NAN;
        if rep == 1 {
            let ql = &q;
            let w = S::WORDS;
            let mut g = vec![0.0f64; n * n * w];
            let mut tmp = [0.0f64; 2];
            for row in ql.chunks(n) {
                for x in 0..n {
                    for y in 0..n {
                        (row[x].conj() * row[y]).to_words(&mut tmp);
                        for k in 0..w {
                            g[(x * n + y) * w + k] += tmp[k];
                        }
                    }
                }
            }
            comm.allreduce_sum(&mut g).map_err(|e| e.to_string())?;
            let mut s = 0.0;
            for x in 0..n {
                for y in 0..n {
                    let mut z = S::from_words(&g[(x * n + y) * w..]);
                    if x == y {
                        z -= S::one();
                    }
                    s += z.abs2();
                }
            }
            orth = s.sqrt();
        }
        if me == 0 && rep > 0 {
            println!(
                "S4BENCH mode={mode} variant={variant} np={np} m={m} n={n} kind={} threads={threads} chunk={} rep={rep} leaves={:.4} local_tree={:.4} gather={:.4} tree={:.4} form_q={:.4} svd={:.4} total={:.4} peak_rss_mib_max={:.0} sigma1={:.6e} orth={:.2e} gathered_words={}",
                if S::IS_REAL { "r" } else { "c" },
                stats.counts.chunk_rows,
                mx[0],
                mx[1],
                mx[2],
                mx[3],
                mx[4],
                mx[5],
                mx[6],
                mx[7],
                sv.sigma.first().copied().unwrap_or(0.0),
                orth,
                stats.counts.gathered_words
            );
        }
        if rep > 0 {
            totals.push(mx[6]);
        }
        rss_max = mx[7];
    }
    if me == 0 && !totals.is_empty() {
        let mut s = totals.clone();
        s.sort_by(f64::total_cmp);
        println!(
            "S4BENCH-SUMMARY mode={mode} variant={variant} np={np} m={m} n={n} kind={} min={:.4} median={:.4} gflops_at_min={:.2} peak_rss_mib_max={:.0} block_mib={:.1}",
            if S::IS_REAL { "r" } else { "c" },
            s[0],
            s[s.len() / 2],
            flops / s[0] / 1e9,
            rss_max,
            ((hi - lo) as usize * n * std::mem::size_of::<S>()) as f64 / (1u64 << 20) as f64
        );
    }
    Ok(())
}

pub fn run<C: Comm>(comm: &mut C, args: &[String]) -> Result<(), String> {
    let mode = args.first().map(String::as_str).unwrap_or("weak");
    let rows: u64 = args.get(1).and_then(|s| s.parse().ok()).ok_or("rows")?;
    let n: usize = args.get(2).and_then(|s| s.parse().ok()).ok_or("n")?;
    let kind = args.get(3).map(String::as_str).unwrap_or("r");
    let reps: usize = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(3);
    let variant = args.get(5).map(String::as_str).unwrap_or("factors");
    if !["factors", "inplace"].contains(&variant) {
        return Err(format!("variant {variant}: factors or inplace"));
    }
    match kind {
        "c" => bench::<c64, C>(comm, mode, rows, n, reps, variant),
        _ => bench::<f64, C>(comm, mode, rows, n, reps, variant),
    }
}
