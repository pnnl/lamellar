//! TSQR benchmark: weak or strong scaling of `tsqr` + `form_q` (+ the small SVD) on a synthetic matrix whose entries
//! depend only on the global index (the same matrix at every PE count).
//!
//! ```text
//! solvers-dist s4-bench <weak|strong> <rows: per PE (weak) or global (strong)> <n> <r|c> <reps>
//! ```
//!
//! Prints one `S4BENCH` line per repetition (phase seconds: the maximum over the PEs; leaves, local tree, gather,
//! PE-level tree, form_q, svd, total) and a `S4BENCH-SUMMARY` line (min and median of the totals, GF/s by the
//! standard counts). Checks `||Q^H Q - I||_F` on the first repetition.

use lamellar_solvers::c64;
use lamellar_solvers::comm::Comm;
use lamellar_solvers::dense::{SvdOpts, svd};
use lamellar_solvers::scalar::Scalar;
use lamellar_solvers::tsqr::{DistTallMat, TsqrOpts, tsqr};
use lamellar_solvers_dist_tests::mix;
use std::time::Instant;

fn entry<S: Scalar>(g: u64) -> S {
    let a = mix(0x54_5351 ^ mix(g));
    let b = mix(a);
    let f = |h: u64| (h >> 11) as f64 / (1u64 << 53) as f64 - 0.5;
    S::from_parts(f(a), f(b))
}

fn bench<S: Scalar, C: Comm>(
    comm: &mut C,
    mode: &str,
    rows: u64,
    n: usize,
    reps: usize,
) -> Result<(), String> {
    let (me, np) = (comm.rank(), comm.size());
    let m = if mode == "weak" {
        rows * np as u64
    } else {
        rows
    };
    let (lo, hi) = (me as u64 * m / np as u64, (me as u64 + 1) * m / np as u64);
    let base: Vec<S> = (lo..hi)
        .flat_map(|i| (0..n as u64).map(move |j| entry::<S>(i * n as u64 + j)))
        .collect();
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
    let flops = {
        let (mf, nf) = (m as f64, n as f64);
        let c = if S::IS_REAL { 1.0 } else { 4.0 };
        2.0 * c * (2.0 * mf * nf * nf - 2.0 / 3.0 * nf * nf * nf)
    };
    for rep in 0..=reps {
        comm.barrier().map_err(|e| e.to_string())?;
        let t0 = Instant::now();
        let a = DistTallMat::from_local(m, lo..hi, n, base.clone()).map_err(|e| e.to_string())?;
        let out = tsqr(comm, a, &opts).map_err(|e| e.to_string())?;
        let t1 = Instant::now();
        let q = out.result.form_q().map_err(|e| e.to_string())?;
        let tq = t1.elapsed().as_secs_f64();
        let t2 = Instant::now();
        let sv = svd(
            out.result.r().as_ref(),
            &SvdOpts::new().with_compute_u(false),
        )
        .map_err(|e| e.to_string())?;
        let tsvd = t2.elapsed().as_secs_f64();
        let total = t0.elapsed().as_secs_f64();
        let tm = &out.stats.timings;
        // the maximum over the PEs of every phase: all-reduce of a P-slot buffer per phase
        let ph = [
            tm.leaves,
            tm.local_tree,
            tm.gather,
            tm.tree,
            tq,
            tsvd,
            total,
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
            let ql = q.into_local();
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
                "S4BENCH mode={mode} np={np} m={m} n={n} kind={} threads={threads} chunk={} rep={rep} leaves={:.4} local_tree={:.4} gather={:.4} tree={:.4} form_q={:.4} svd={:.4} total={:.4} sigma1={:.6e} orth={:.2e} gathered_words={}",
                if S::IS_REAL { "r" } else { "c" },
                out.stats.counts.chunk_rows,
                mx[0],
                mx[1],
                mx[2],
                mx[3],
                mx[4],
                mx[5],
                mx[6],
                sv.sigma.first().copied().unwrap_or(0.0),
                orth,
                out.stats.counts.gathered_words
            );
        }
        if rep > 0 {
            totals.push(mx[6]);
        }
    }
    if me == 0 && !totals.is_empty() {
        let mut s = totals.clone();
        s.sort_by(f64::total_cmp);
        println!(
            "S4BENCH-SUMMARY mode={mode} np={np} m={m} n={n} kind={} min={:.4} median={:.4} gflops_at_min={:.2}",
            if S::IS_REAL { "r" } else { "c" },
            s[0],
            s[s.len() / 2],
            flops / s[0] / 1e9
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
    match kind {
        "c" => bench::<c64, C>(comm, mode, rows, n, reps),
        _ => bench::<f64, C>(comm, mode, rows, n, reps),
    }
}
