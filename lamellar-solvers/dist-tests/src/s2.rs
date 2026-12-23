//! SOLV-S2 (Riemannian L-BFGS on Stiefel products) on the launched team.
//!
//! ```text
//! solvers-dist s2 [DIR]                 the team result equals the serial one bitwise (f, counts, x) for several
//!                                       configurations and owner maps; with DIR also a full-checkpoint resume under
//!                                       another owner map (bitwise) and an x-only warm restart
//! solvers-dist s2-ckpt-rate DIR GB      write rate of x-only checkpoints of about GB gigabytes (DIR is removed)
//! solvers-dist s2-oracle CASES OUT      run the cases of CASES (JSON) and write the results JSON OUT
//! ```
//!
//! Environment: `S2_RAYON_THREADS` (the rayon pool of the team runs, which use `par = true`; default 1; the serial
//! reference always runs with `par = false`), `S2_COMMIT`, `S2_PROVIDER` (recorded by `s2-oracle`).

#[path = "../../tests/synth/mod.rs"]
#[allow(clippy::all)]
mod synth;

use crate::s4_io::{Json, read_json};
use lamellar_solvers::c64;
use lamellar_solvers::checkpoint::{CheckpointConfig, Slots};
use lamellar_solvers::comm::{Comm, CommError, ReduceOp, SerialComm};
use lamellar_solvers::optim::{
    Factor, HistoryPrecision, LbfgsCheckpoint, LbfgsCounts, LbfgsOpts, LineSearch, Objective,
    PairTransport, ProductVec, Retraction, StiefelProduct, Stop, minimize, minimize_resumable,
};
use lamellar_solvers::scalar::Scalar;
use lamellar_solvers_dist_tests::digest_u64;
use std::path::{Path, PathBuf};
use synth::{Synth, Term, brockett, local_pieces, procrustes, random_owner};

type R<T> = Result<T, String>;

fn e2s<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

fn threads() -> usize {
    std::env::var("S2_RAYON_THREADS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1)
}

/// The global rayon pool (once per process).
fn pool() {
    let _ = rayon::ThreadPoolBuilder::new()
        .num_threads(threads())
        .build_global();
}

fn obj<S: Scalar>(fs: &[Factor], seed: u64) -> Synth<S> {
    Synth::new(
        fs.iter()
            .enumerate()
            .map(|(i, f)| brockett::<S>(f, 1.0 + i as f64, seed + i as u64))
            .collect(),
    )
}

fn factors() -> Vec<Factor> {
    // two factors split over several pieces (pieces cut at SLOT_ROWS = 16384 rows), small ones, a p = 1 and a
    // near-square factor; small enough for 32-PE network runs (the team runs are latency-bound)
    vec![
        Factor::new(33000, 2).with_pieces(3),
        Factor::new(17000, 3).with_pieces(2).with_weight(2.0),
        Factor::new(500, 4),
        Factor::new(64, 1).with_weight(0.5),
        Factor::new(9, 6),
    ]
}

fn npieces(fs: &[Factor]) -> usize {
    fs.iter().map(|f| f.pieces as usize).sum()
}

struct Serial<S> {
    f: u64,
    counts: LbfgsCounts,
    x: Vec<Vec<S>>,
    digest: u64,
}

fn serial<S: Scalar>(fs: &[Factor], opts: &LbfgsOpts) -> R<Serial<S>> {
    let m = StiefelProduct::<S>::serial(fs.to_vec()).map_err(e2s)?;
    let mut c = SerialComm;
    let mut x = m.random_point(&mut c, 5).map_err(e2s)?;
    let o = minimize(
        &mut c,
        &m,
        &mut obj::<S>(fs, 3),
        &mut x,
        &opts.clone().with_par(false),
    )
    .map_err(e2s)?;
    if o.result.stop != Stop::Gradient {
        return Err(format!("serial reference stopped with {:?}", o.result.stop));
    }
    let xs: Vec<Vec<S>> = local_pieces(&m, &x).into_iter().map(|p| p.1).collect();
    let mut words = vec![
        o.result.f.to_bits(),
        o.stats.counts.iterations,
        o.stats.counts.grad_evals,
    ];
    for p in &xs {
        for v in p {
            words.push(v.re().to_bits());
            words.push(v.im().to_bits());
        }
    }
    Ok(Serial {
        f: o.result.f.to_bits(),
        counts: o.stats.counts,
        x: xs,
        digest: digest_u64(&words),
    })
}

fn same_x<S: Scalar>(m: &StiefelProduct<S>, x: &ProductVec<S>, r: &Serial<S>) -> bool {
    local_pieces(m, x).iter().all(|(j, v)| {
        v.len() == r.x[*j].len() && v.iter().zip(&r.x[*j]).all(|(a, b)| a.bits_eq(*b))
    })
}

fn case<S: Scalar, C: Comm>(comm: &mut C, name: &str, opts: &LbfgsOpts, oseed: u64) -> R<u64> {
    let fs = factors();
    let t0 = std::time::Instant::now();
    let r = serial::<S>(&fs, opts)?;
    let ts = t0.elapsed().as_secs_f64();
    let owner = random_owner(npieces(&fs), comm.size(), oseed);
    let m = StiefelProduct::<S>::new(comm, fs.clone(), owner).map_err(e2s)?;
    let mut x = m.random_point(comm, 5).map_err(e2s)?;
    let t1 = std::time::Instant::now();
    let o = minimize(
        comm,
        &m,
        &mut obj::<S>(&fs, 3),
        &mut x,
        &opts.clone().with_par(true),
    )
    .map_err(e2s)?;
    if comm.rank() == 0 {
        let it = o.stats.counts.iterations.max(1) as f64;
        let tt = t1.elapsed().as_secs_f64();
        println!(
            "  S2 {name}: {} iterations, {} grad evals; team {tt:.2}s ({:.2} ms/iter), serial {ts:.2}s ({:.2} ms/iter)",
            o.stats.counts.iterations,
            o.stats.counts.grad_evals,
            1e3 * tt / it,
            1e3 * ts / it
        );
    }
    if o.result.f.to_bits() != r.f || !o.stats.counts.bitwise_eq(&r.counts) {
        return Err(format!(
            "{name}: f or counts differ from the serial run ({} vs {})",
            o.result.f,
            f64::from_bits(r.f)
        ));
    }
    if !same_x(&m, &x, &r) {
        return Err(format!(
            "{name}: x differs from the serial run on PE {}",
            comm.rank()
        ));
    }
    Ok(r.digest)
}

fn resume<C: Comm>(comm: &mut C, dir: &Path, full: bool) -> R<u64> {
    let fs = factors();
    let opts = LbfgsOpts::new(1e-7, 1500)
        .with_memory(5)
        .with_memory(5)
        .with_reorth_every(4);
    let r = serial::<c64>(&fs, &opts)?;
    let n = npieces(&fs);
    let d = dir.join(if full { "s2-full" } else { "s2-x" });
    let cfg = || {
        CheckpointConfig::new(d.clone(), 2)
            .with_slots(Slots::Two)
            .with_verify(true)
    };
    let stop_at = 6u64;
    {
        let m = StiefelProduct::<c64>::new(comm, fs.clone(), random_owner(n, comm.size(), 11))
            .map_err(e2s)?;
        let mut ck = LbfgsCheckpoint::new(comm, &m, &opts, cfg(), full).map_err(e2s)?;
        let mut x = m.random_point(comm, 5).map_err(e2s)?;
        let res = minimize_resumable(
            comm,
            &m,
            &mut obj::<c64>(&fs, 3),
            &mut x,
            &opts,
            None,
            Vec::new(),
            |_, c, st| {
                ck.write(c, &st)?;
                if st.cursor().iter() == stop_at {
                    Err("stop".into())
                } else {
                    Ok(())
                }
            },
        );
        if res.is_ok() {
            return Err("the interrupted run did not stop".into());
        }
    }
    let m = StiefelProduct::<c64>::new(comm, fs.clone(), random_owner(n, comm.size(), 12))
        .map_err(e2s)?;
    let mut ck = LbfgsCheckpoint::new(comm, &m, &opts, cfg(), full).map_err(e2s)?;
    let l = ck.load(comm, &m).map_err(e2s)?.ok_or("no checkpoint")?;
    if l.start.cursor.iter() != stop_at {
        return Err(format!("loaded iteration {}", l.start.cursor.iter()));
    }
    let mut x = l.x;
    let o = minimize_resumable(
        comm,
        &m,
        &mut obj::<c64>(&fs, 3),
        &mut x,
        &opts,
        Some(l.start),
        l.history,
        |_, _, _| Ok(()),
    )
    .map_err(e2s)?;
    comm.barrier().map_err(e2s)?;
    if comm.rank() == 0 {
        std::fs::remove_dir_all(&d).map_err(e2s)?;
    }
    if full {
        if o.result.f.to_bits() != r.f
            || !o.stats.counts.bitwise_eq(&r.counts)
            || !same_x(&m, &x, &r)
        {
            return Err("full resume differs from the uninterrupted serial run".into());
        }
        Ok(r.digest)
    } else {
        let (a, b) = (o.result.f, f64::from_bits(r.f));
        if o.stats.counts.warm_restarts != 1
            || o.stats.counts.rebuild_iters == 0
            || (a - b).abs() > 1e-10 * b.abs().max(1.0)
        {
            return Err(format!(
                "warm restart: f {a} vs {b}, counts {:?}",
                o.stats.counts.warm_restarts
            ));
        }
        Ok(digest_u64(&[
            o.stats.counts.iterations,
            o.result.f.to_bits(),
        ]))
    }
}

/// `Comm::split` on a proper subset (the members' sub-communicator sums over the members only; non-members get
/// `None`), twice in a row, then on every PE.
fn split_check<C: Comm>(comm: &mut C) -> R<()> {
    let np = comm.size();
    let me = comm.rank();
    for members in [
        (0..np.saturating_sub(1).max(1) as u32).collect::<Vec<u32>>(),
        (1..np as u32).step_by(2).collect(),
        (0..np as u32).collect(),
    ] {
        if members.is_empty() {
            continue;
        }
        let sub = comm.split(&members).map_err(e2s)?;
        let mine = members.contains(&(me as u32));
        let local: R<()> = match (sub, mine) {
            (Some(mut s), true) => {
                let mut v = [1.0, me as f64];
                s.allreduce_sum(&mut v).map_err(e2s)?;
                let want: f64 = members.iter().map(|&p| p as f64).sum();
                if v[0] != members.len() as f64 || v[1] != want || s.size() != members.len() {
                    Err(format!("split {members:?}: sums {v:?}, size {}", s.size()))
                } else {
                    Ok(())
                }
            }
            (None, false) => Ok(()),
            (s, _) => Err(format!(
                "split {members:?}: PE {me} got {}",
                if s.is_some() { "a team" } else { "none" }
            )),
        };
        if lamellar_solvers::comm::any_failed(comm, local.is_err()).map_err(e2s)? {
            return Err(local
                .err()
                .unwrap_or_else(|| format!("split {members:?} failed on another PE")));
        }
    }
    Ok(())
}

/// `s2 [DIR]`: the digests (equal on every PE count, backend and thread count).
pub fn run<C: Comm>(comm: &mut C, rest: &[String]) -> R<Vec<(String, u64)>> {
    pool();
    split_check(comm)?;
    let mut out = Vec::new();
    let armijo = LbfgsOpts::new(1e-7, 1500).with_memory(5);
    out.push((
        "s2-f64-armijo".into(),
        case::<f64, C>(comm, "f64 armijo", &armijo, 1)?,
    ));
    out.push((
        "s2-f64-armijo-owner2".into(),
        case::<f64, C>(comm, "f64 armijo owner 2", &armijo, 2)?,
    ));
    let wolfe = LbfgsOpts::new(1e-7, 1500)
        .with_memory(5)
        .with_line_search(LineSearch::WOLFE)
        .with_retraction(Retraction::Qr)
        .with_reorth_every(7)
        .with_nonmonotone(3);
    out.push((
        "s2-c64-wolfe-qr".into(),
        case::<c64, C>(comm, "c64 wolfe qr", &wolfe, 3)?,
    ));
    let f32h = LbfgsOpts::new(1e-7, 1500)
        .with_memory(5)
        .with_history(HistoryPrecision::F32)
        .with_pairs(PairTransport::Embedded);
    out.push((
        "s2-c64-f32-embedded".into(),
        case::<c64, C>(comm, "c64 f32 embedded", &f32h, 4)?,
    ));
    if let Some(dir) = rest.first() {
        let dir = PathBuf::from(dir);
        out.push(("s2-resume-full".into(), resume(comm, &dir, true)?));
        out.push(("s2-warm-restart".into(), resume(comm, &dir, false)?));
    }
    Ok(out)
}

// ------------------------------------------------------------------------------------------------ checkpoint rate

/// `f = sum_r (1 + r mod 7) sum_k (k + 1) |x_rk|^2` (cheap, no stored spectrum; per-piece exact slots).
struct Cheap;

impl Cheap {
    fn eval<S: Scalar, C: Comm + ?Sized>(
        &self,
        comm: &mut C,
        m: &StiefelProduct<S>,
        x: &ProductVec<S>,
        mut g: Option<&mut ProductVec<S>>,
    ) -> Result<f64, CommError> {
        let mut buf = vec![0.0; m.num_pieces()];
        let mut gs: Vec<&mut [S]> = match g.as_mut() {
            Some(g) => g.slices_mut().collect(),
            None => Vec::new(),
        };
        for (l, (&j, xs)) in m.local_pieces().iter().zip(x.slices()).enumerate() {
            let (fi, r0, rows) = m.piece_info(j).unwrap_or((0, 0, 0));
            let p = m.factors()[fi].cols;
            let mut v = 0.0;
            for r in 0..rows {
                let a = 1.0 + ((r0 as usize + r) % 7) as f64;
                for k in 0..p {
                    let w = a * (k + 1) as f64;
                    v += w * xs[r * p + k].abs2();
                    if let Some(gl) = gs.get_mut(l) {
                        gl[r * p + k] = xs[r * p + k].mul_real(2.0 * w);
                    }
                }
            }
            buf[j] = if v == 0.0 { 0.0 } else { v };
        }
        comm.allreduce_sum(&mut buf)?;
        Ok(buf.iter().sum())
    }
}

impl<S: Scalar> Objective<S> for Cheap {
    type Error = CommError;
    fn value<C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        m: &StiefelProduct<S>,
        x: &ProductVec<S>,
    ) -> Result<f64, CommError> {
        self.eval(comm, m, x, None)
    }
    fn value_grad<C: Comm + ?Sized>(
        &mut self,
        comm: &mut C,
        m: &StiefelProduct<S>,
        x: &ProductVec<S>,
        g: &mut ProductVec<S>,
    ) -> Result<f64, CommError> {
        self.eval(comm, m, x, Some(g))
    }
}

fn max_f64<C: Comm>(comm: &mut C, v: f64) -> R<f64> {
    let mut b = [v.max(0.0).to_bits()];
    comm.allreduce_u64(&mut b, ReduceOp::Max).map_err(e2s)?;
    Ok(f64::from_bits(b[0]))
}

/// `s2-ckpt-rate DIR GB`: x-only checkpoints (c64, `2 np` factors of 4 columns, one piece each) written after each of
/// three iterations, without and with verification; prints the rate of each write (bytes / slowest PE).
pub fn ckpt_rate<C: Comm>(comm: &mut C, rest: &[String]) -> R<()> {
    pool();
    let dir = PathBuf::from(rest.first().ok_or("needs a directory")?);
    let gb: f64 = rest
        .get(1)
        .ok_or("needs the size in GB")?
        .parse()
        .map_err(e2s)?;
    let np = comm.size();
    let k = 2 * np;
    let p = 4usize;
    let slot = lamellar_solvers::optim::SLOT_ROWS;
    let rows = (((gb * 1e9) / (k * p * 16) as f64 / slot as f64).ceil() as u64).max(1) * slot;
    let fs: Vec<Factor> = (0..k).map(|_| Factor::new(rows, p)).collect();
    let bytes = (k as u64 * rows * p as u64 * 16) as f64;
    let owner: Vec<u32> = (0..k).map(|j| (j % np) as u32).collect();
    let m = StiefelProduct::<c64>::new(comm, fs, owner).map_err(e2s)?;
    let x0 = m.random_point(comm, 1).map_err(e2s)?;
    let opts = LbfgsOpts::new(1e-12, 3).with_memory(2);
    for verify in [false, true] {
        let d = dir.join(if verify { "verify" } else { "plain" });
        let cfg = CheckpointConfig::new(d.clone(), 3)
            .with_slots(Slots::Two)
            .with_verify(verify);
        let mut ck = LbfgsCheckpoint::new(comm, &m, &opts, cfg, false).map_err(e2s)?;
        let mut times = Vec::new();
        let mut x = x0.clone();
        let r = minimize_resumable(
            comm,
            &m,
            &mut Cheap,
            &mut x,
            &opts,
            None,
            Vec::new(),
            |_, c, st| {
                ck.write(c, &st)?;
                times.push(ck.last_write_seconds());
                Ok(())
            },
        );
        match r {
            Ok(_)
            | Err(lamellar_solvers::SolverError::Method(
                lamellar_solvers::optim::LbfgsFailure::NotConverged { .. },
            )) => {}
            Err(e) => return Err(e.to_string()),
        }
        for (i, t) in times.iter().enumerate() {
            let tm = max_f64(comm, *t)?;
            if comm.rank() == 0 {
                println!(
                    "  S2 CKPT verify={verify} write {} bytes={:.3e} slowest-PE {tm:.3}s rate {:.3} GB/s",
                    i + 1,
                    bytes,
                    bytes / tm / 1e9
                );
            }
        }
        comm.barrier().map_err(e2s)?;
        if comm.rank() == 0 {
            std::fs::remove_dir_all(&d).map_err(e2s)?;
        }
        comm.barrier().map_err(e2s)?;
    }
    if comm.rank() == 0 {
        let _ = std::fs::remove_dir(&dir);
        println!("  S2 CKPT removed {}", dir.display());
    }
    Ok(())
}

// ------------------------------------------------------------------------------------------------ oracle driver

/// `s2-oracle CASES OUT`. CASES: `{"cases": {id: case}}` with
/// `case = {"scalar": "f64"|"c64", "factors": [{"rows", "cols", "weight"?, "pieces"?}], "objective": {"kind":
/// "brockett"|"procrustes", "seed", "q"?}, "start_seed", "owner_seed"?, "opts": {"gtol", "max_iters", "memory"?,
/// "retraction"?: "polar"|"qr", "line_search"?: "armijo"|"wolfe", "history"?: "f64"|"f32"}, "f_tol"?}`.
/// OUT: `{"implementation": {...}, "results": {id: {f, f_star, grad_norm, gtol, iterations, stop, ortho_defect,
/// precision, value_noise, status}}}`; a case FAILs if it does not reach `gtol` (a noise-floor or gradient-floor stop
/// above `gtol` included) or misses a known optimum by more than `f_tol` (default `1e-10 max(1, |f*|)`).
pub fn oracle<C: Comm>(comm: &mut C, rest: &[String]) -> R<()> {
    pool();
    let cases = read_json(Path::new(rest.first().ok_or("needs the cases file")?))?;
    let outp = PathBuf::from(rest.get(1).ok_or("needs the results path")?);
    let mut results = Vec::new();
    let mut fails = 0;
    for (id, c) in cases.at("cases")?.obj()? {
        let r = match c.at("scalar")?.str()? {
            "f64" => oracle_case::<f64, C>(comm, c),
            "c64" => oracle_case::<c64, C>(comm, c),
            s => Err(format!("scalar {s}")),
        };
        let v = match r {
            Ok(v) => v,
            Err(e) => Json::obj_of(vec![
                ("status", Json::Str("FAIL".into())),
                ("error", Json::Str(e)),
            ]),
        };
        let pass = matches!(v.get("status"), Some(Json::Str(s)) if s == "PASS");
        if !pass {
            fails += 1;
        }
        if comm.rank() == 0 {
            println!("  {} {id}", if pass { "PASS" } else { "FAIL" });
        }
        results.push((id.clone(), v));
    }
    if comm.rank() == 0 {
        let env = |k: &str| Json::Str(std::env::var(k).unwrap_or_default());
        let doc = Json::obj_of(vec![
            (
                "implementation",
                Json::obj_of(vec![
                    ("name", Json::Str("lamellar-solvers optim".into())),
                    ("commit", env("S2_COMMIT")),
                    ("provider", env("S2_PROVIDER")),
                    ("pes", Json::i(comm.size() as i64)),
                    ("rayon_threads", Json::i(threads() as i64)),
                ]),
            ),
            ("results", Json::Obj(results)),
        ]);
        let mut s = String::new();
        doc.write(&mut s);
        let tmp = outp.with_extension("partial");
        std::fs::write(&tmp, s).map_err(e2s)?;
        std::fs::rename(&tmp, &outp).map_err(e2s)?;
    }
    if fails > 0 {
        Err(format!("{fails} cases failed"))
    } else {
        Ok(())
    }
}

fn oracle_case<S: Scalar, C: Comm>(comm: &mut C, c: &Json) -> R<Json> {
    let mut fs = Vec::new();
    for f in c.at("factors")?.arr()? {
        let mut fa = Factor::new(f.at("rows")?.num()? as u64, f.at("cols")?.num()? as usize);
        if let Some(w) = f.get("weight") {
            fa = fa.with_weight(w.num()?);
        }
        if let Some(k) = f.get("pieces") {
            fa = fa.with_pieces(k.num()? as u32);
        }
        fs.push(fa);
    }
    let ob = c.at("objective")?;
    let seed = ob.at("seed")?.num()? as u64;
    let terms: Vec<Term<S>> = match ob.at("kind")?.str()? {
        "brockett" => fs
            .iter()
            .enumerate()
            .map(|(i, f)| brockett(f, 1.0, seed + i as u64))
            .collect(),
        "procrustes" => {
            let q = ob
                .get("q")
                .map(|v| v.num())
                .transpose()?
                .map(|v| v as usize);
            fs.iter()
                .enumerate()
                .map(|(i, f)| procrustes(f, q.unwrap_or(f.cols).max(f.cols), 1.0, seed + i as u64))
                .collect()
        }
        k => return Err(format!("objective kind {k}")),
    };
    let mut ob = Synth::new(terms);
    let fstar = ob.optimum(&fs);
    let o = c.at("opts")?;
    let mut opts =
        LbfgsOpts::new(o.at("gtol")?.num()?, o.at("max_iters")?.num()? as u64).with_par(true);
    if let Some(v) = o.get("memory") {
        opts = opts.with_memory(v.num()? as usize);
    }
    match o.get("retraction").map(|v| v.str()).transpose()? {
        None | Some("polar") => {}
        Some("qr") => opts = opts.with_retraction(Retraction::Qr),
        Some(s) => return Err(format!("retraction {s}")),
    }
    match o.get("line_search").map(|v| v.str()).transpose()? {
        None | Some("armijo") => {}
        Some("wolfe") => opts = opts.with_line_search(LineSearch::WOLFE),
        Some(s) => return Err(format!("line_search {s}")),
    }
    match o.get("history").map(|v| v.str()).transpose()? {
        None | Some("f64") => {}
        Some("f32") => opts = opts.with_history(HistoryPrecision::F32),
        Some(s) => return Err(format!("history {s}")),
    }
    let oseed = c
        .get("owner_seed")
        .map(|v| v.num())
        .transpose()?
        .unwrap_or(1.0) as u64;
    let owner = random_owner(npieces(&fs), comm.size(), oseed);
    let m = StiefelProduct::<S>::new(comm, fs.clone(), owner).map_err(e2s)?;
    let mut x = m
        .random_point(comm, c.at("start_seed")?.num()? as u64)
        .map_err(e2s)?;
    let gtol = opts.gtol;
    let (f, gn, it, stop, defect, prec, noise, err) =
        match minimize(comm, &m, &mut ob, &mut x, &opts) {
            Ok(o) => {
                let r = o.result;
                (
                    r.f,
                    r.grad_norm,
                    r.iterations,
                    format!("{:?}", r.stop),
                    r.ortho_defect,
                    r.precision.to_string(),
                    r.value_noise,
                    None,
                )
            }
            Err(e) => (
                f64::NAN,
                f64::NAN,
                0,
                "error".into(),
                f64::NAN,
                String::new(),
                f64::NAN,
                Some(e.to_string()),
            ),
        };
    let converged = gn <= gtol;
    let f_ok = match fstar {
        Some(fs) => {
            let tol = c
                .get("f_tol")
                .map(|v| v.num())
                .transpose()?
                .unwrap_or(1e-10 * fs.abs().max(1.0));
            (f - fs).abs() <= tol
        }
        None => true,
    };
    let status = if err.is_none() && converged && f_ok {
        "PASS"
    } else {
        "FAIL"
    };
    let num = |v: f64| {
        if v.is_finite() {
            Json::f(v)
        } else {
            Json::Str(if v.is_nan() {
                "nan".into()
            } else {
                "inf".into()
            })
        }
    };
    let mut v = vec![
        ("f", num(f)),
        ("f_star", fstar.map_or(Json::Null, num)),
        ("grad_norm", num(gn)),
        ("gtol", Json::f(gtol)),
        ("iterations", Json::i(it as i64)),
        ("stop", Json::Str(stop)),
        ("ortho_defect", num(defect)),
        ("precision", Json::Str(prec)),
        ("value_noise", num(noise)),
        ("status", Json::Str(status.into())),
    ];
    if let Some(e) = err {
        v.push(("error", Json::Str(e)));
    }
    Ok(Json::obj_of(v))
}
