//! The S1 oracle driver: runs the block eigensolvers on the oracle's cases (`reference/physics.json` and
//! `reference/synthetic.json`) and writes the results JSON that the oracle's checker reads, with every case's
//! eigenvector block as an `.npy` next to it. Every PE runs every selected case; the operators are distributed over
//! the PEs in an even row layout; PE 0 writes the files.
//!
//! ```text
//! solvers-dist s1-oracle <oracle repo root> <results.json> <auto|chfsi|lobpcg|lanczos> [standard|pencil|all|<id,id,..>
//!                                                                                   |part-block_sorted|part-original]
//! ```
//!
//! The tolerance passed is the case's `eta` (`ResidualTol::Absolute`), the kernel threshold its `tau`
//! (`KernelTol::Absolute`); the solvers converge at `eta / 2` and verify at `eta` (T2). Environment:
//! `S1_RAYON_THREADS` (rayon pool per PE, default 1), `S1_COMMIT` and `S1_PROVIDER` (recorded in the
//! `implementation` block), `S1_SEED` (default 1), `S1_LOBPCG_EVERY` (LOBPCG's `ckpt_every`, default 50).
//!
//! Cross-process checkpointing (`S1_CKPT_DIR`): every boundary of the solve is written to `<dir>/<case>/` by a
//! [`Checkpointer`] (the state block padded to a fixed width, the cursor and the counts as state entries);
//! `S1_CKPT_ABORT=k` aborts the process right after checkpoint `k` is published (a kill at a boundary);
//! `S1_CKPT_RESUME=1` resumes every case from its latest checkpoint, at this PE count or another
//! (`load_blocks_remap`). The results then carry the counts' bit patterns (`counts_bits`) and `resumed`.

use crate::s1_io::{NpzScalar, csr_rows, read_part, write_npy};
use crate::s4_io::{Json, read_json};
use lamellar_solvers::checkpoint::{
    BlockElem, BlockResume, CheckpointConfig, Checkpointer, Contiguous,
};
use lamellar_solvers::comm::{Comm, TeamComm};
use lamellar_solvers::eigen::{
    BlockJacobi, BlockReduction, ChFsiOpts, EigCounts, EigCursor, EigOpts, EigStep, KernelTol,
    LanczosOpts, LobpcgOpts, Method, Problem, ResidualTol, Route, solve, solve_resumable,
};
use lamellar_solvers::layout::{DistOperator, Partition};
use lamellar_solvers::linear::OpProps;
use lamellar_solvers::scalar::Scalar;
use lamellar_solvers::sparse::{CsrMatrix, CsrOperator};
use lamellar_solvers::{CallbackError, Start, c64};
use std::path::{Path, PathBuf};
use std::time::Instant;

type R<T> = Result<T, String>;

/// The halo width of the operators (columns per product group).
const MAX_WIDTH: usize = 64;

fn e2s<E: std::fmt::Debug>(e: E) -> String {
    format!("{e:?}")
}

/// One case of a reference file.
struct Case<'a> {
    id: String,
    c: &'a Json,
}

fn method_of(name: &str) -> R<Method> {
    Ok(match name {
        "auto" => Method::Auto,
        "chfsi" => Method::ChFsi(ChFsiOpts::new()),
        "lobpcg" => {
            let every: u64 = std::env::var("S1_LOBPCG_EVERY")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(50);
            Method::Lobpcg(LobpcgOpts::new().with_ckpt_every(every))
        }
        "lanczos" => Method::Lanczos(LanczosOpts::new()),
        m => return Err(format!("method {m}: auto, chfsi, lobpcg or lanczos")),
    })
}

/// Collect `X` (`n x k`, row-major) on every PE: each PE adds its rows into a zero block.
fn gather<S: Scalar>(
    comm: &mut TeamComm,
    n: usize,
    k: usize,
    start: usize,
    local: &[S],
) -> R<(Vec<f64>, Vec<f64>)> {
    let w = if S::IS_REAL { 1 } else { 2 };
    let mut g = vec![0.0f64; n * k * w];
    for (i, v) in local.iter().enumerate() {
        let o = (start * k + i) * w;
        g[o] = v.re();
        if w == 2 {
            g[o + 1] = v.im();
        }
    }
    comm.allreduce_sum(&mut g).map_err(e2s)?;
    if w == 1 {
        Ok((g, Vec::new()))
    } else {
        Ok((
            g.iter().step_by(2).copied().collect(),
            g.iter().skip(1).step_by(2).copied().collect(),
        ))
    }
}

/// The counters as checkpoint state entries (`s1k_*`, floats as bit patterns): [`EigCounts`] has no encoding of its
/// own, and a cross-process resume needs every field bitwise.
fn counts_entries(c: &EigCounts) -> Vec<(String, String)> {
    let u = |k: &str, v: u64| (format!("s1k_{k}"), format!("{v:x}"));
    let f = |k: &str, v: f64| (format!("s1k_{k}"), format!("{:x}", v.to_bits()));
    vec![
        u("iterations", c.iterations),
        u("restarts", c.restarts),
        u("products_a", c.products_a),
        u("products_b", c.products_b),
        u("precond_applies", c.precond_applies),
        u("tsqr_calls", c.tsqr_calls),
        u("svqb_dropped", c.svqb_dropped),
        u("locked", c.locked),
        u("block", c.block),
        u("growths", c.growths),
        u("degree", u64::from(c.degree)),
        f("bounds_lo", c.bounds.0),
        f("bounds_hi", c.bounds.1),
        u("bound_raises", c.bound_raises),
        u("reorth", c.reorth),
        f("delta", c.delta),
        u("deflation_restarts", c.deflation_restarts),
        f("max_residual", c.max_residual),
        ("s1k_route".into(), format!("{:?}", c.route)),
        f("ker_b_ratio", c.ker_b_ratio),
    ]
}

/// The inverse of [`counts_entries`].
fn counts_from(e: &[(String, String)]) -> R<EigCounts> {
    let get = |k: &str| -> R<&str> {
        let key = format!("s1k_{k}");
        e.iter()
            .find(|(a, _)| *a == key)
            .map(|(_, v)| v.as_str())
            .ok_or(format!("checkpoint: no {key}"))
    };
    let u = |k: &str| -> R<u64> { u64::from_str_radix(get(k)?, 16).map_err(e2s) };
    let f = |k: &str| -> R<f64> { u(k).map(f64::from_bits) };
    let mut c = EigCounts::default();
    c.iterations = u("iterations")?;
    c.restarts = u("restarts")?;
    c.products_a = u("products_a")?;
    c.products_b = u("products_b")?;
    c.precond_applies = u("precond_applies")?;
    c.tsqr_calls = u("tsqr_calls")?;
    c.svqb_dropped = u("svqb_dropped")?;
    c.locked = u("locked")?;
    c.block = u("block")?;
    c.growths = u("growths")?;
    c.degree = u32::try_from(u("degree")?).map_err(e2s)?;
    c.bounds = (f("bounds_lo")?, f("bounds_hi")?);
    c.bound_raises = u("bound_raises")?;
    c.reorth = u("reorth")?;
    c.delta = f("delta")?;
    c.deflation_restarts = u("deflation_restarts")?;
    c.max_residual = f("max_residual")?;
    let r = get("route")?;
    let routes = [
        Route::ChFsi,
        Route::ChFsiReduced,
        Route::Lobpcg,
        Route::Lanczos,
    ];
    c.route = if r == "None" {
        None
    } else {
        Some(
            routes
                .into_iter()
                .find(|x| format!("{:?}", Some(*x)) == r)
                .ok_or(format!("checkpoint: route {r}"))?,
        )
    };
    c.ker_b_ratio = f("ker_b_ratio")?;
    Ok(c)
}

/// The checkpointing settings of the run (environment).
#[derive(Clone)]
struct CkptEnv {
    dir: PathBuf,
    abort_at: Option<u64>,
    resume: bool,
}

/// One case's checkpointing: the state block padded to `w` columns, so that the checkpointer's block length is
/// fixed (`n_local * w` elements at global offset `row * w`, any PE count).
struct CkRun {
    cp: Checkpointer,
    w: usize,
    nl: usize,
    lo: u64,
    me: usize,
    abort_at: Option<u64>,
    resume: bool,
    written: u64,
}

impl CkRun {
    fn open(
        comm: &mut TeamComm,
        env: &CkptEnv,
        id: &str,
        opts: &EigOpts,
        range: std::ops::Range<u64>,
        n: u64,
    ) -> R<Self> {
        let w = 4 * opts.block_for() + 2;
        let nl = (range.end - range.start) as usize;
        let mut identity = opts.identity_entries();
        identity.push(("case_id".into(), id.into()));
        identity.push(("case_w".into(), w.to_string()));
        let ident = id.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
        });
        let w64 = w as u64;
        let cp = Checkpointer::with_identity(
            comm,
            CheckpointConfig::new(env.dir.join(id), ident),
            range.start * w64,
            nl * w,
            n * w64,
            identity,
        )
        .map_err(e2s)?;
        Ok(Self {
            cp,
            w,
            nl,
            lo: range.start * w64,
            me: comm.rank(),
            abort_at: env.abort_at,
            resume: env.resume,
            written: 0,
        })
    }

    /// The start of a resumed run (from the latest checkpoint, redistributed if it was written at another P).
    fn start<S: Scalar + BlockElem>(
        &mut self,
        comm: &mut TeamComm,
    ) -> R<Option<Start<EigCursor<S>, EigCounts>>> {
        if !self.resume {
            return Ok(None);
        }
        let mut buf = vec![S::zero(); self.nl * self.w];
        let map = Contiguous {
            lo: self.lo,
            len: buf.len() as u64,
        };
        let (state, step, from) = match self
            .cp
            .load_blocks_remap(comm, &map, &mut buf)
            .map_err(e2s)?
        {
            BlockResume::Resumed { state, step, .. } => (state, step, comm.size()),
            BlockResume::Remapped {
                state,
                step,
                from_np,
                ..
            } => (state, step, from_np),
            r => return Err(format!("no checkpoint to resume: {r:?}")),
        };
        let b = state
            .iter()
            .find(|(k, _)| k == "eigc_block")
            .and_then(|(_, v)| usize::from_str_radix(v, 16).ok())
            .ok_or("checkpoint: no block width")?;
        if b > self.w {
            return Err(format!("checkpoint: block {b} wider than {}", self.w));
        }
        let mut st = vec![S::zero(); self.nl * b];
        for i in 0..self.nl {
            st[i * b..(i + 1) * b].copy_from_slice(&buf[i * self.w..i * self.w + b]);
        }
        if self.me == 0 {
            println!("CKPT resumed step {step} (written at {from} PEs, block {b})");
        }
        let cursor = EigCursor::from_entries(&state, st).map_err(e2s)?;
        Ok(Some(Start::new(cursor, counts_from(&state)?)))
    }

    /// The checkpoint callback: write this boundary; abort the process after checkpoint `abort_at`.
    fn write<S: Scalar + BlockElem, C: Comm>(
        &mut self,
        comm: &mut C,
        step: EigStep<'_, S>,
    ) -> Result<(), CallbackError> {
        let cur = step.cursor();
        let b = cur.block;
        if b > self.w {
            return Err(format!("state block {b} wider than {}", self.w).into());
        }
        let mut pad = vec![S::zero(); self.nl * self.w];
        for i in 0..self.nl {
            pad[i * self.w..i * self.w + b].copy_from_slice(&cur.state[i * b..(i + 1) * b]);
        }
        let mut entries = cur.entries();
        entries.extend(counts_entries(step.counts()));
        let n = self.cp.next_step();
        self.cp
            .write_blocks(comm, &pad, &entries, None)
            .map_err(|e| format!("checkpoint write: {e:?}"))?;
        self.written += 1;
        if self.abort_at == Some(self.written) {
            comm.barrier().map_err(|e| format!("{e:?}"))?;
            if self.me == 0 {
                println!(
                    "CKPT abort after checkpoint {n} (iteration {}, block {b})",
                    cur.iteration
                );
                use std::io::Write;
                let _ = std::io::stdout().flush();
            }
            std::process::abort();
        }
        Ok(())
    }
}

/// `solve`, or with checkpointing `solve_resumable` with the [`CkRun`] callback (and its start).
macro_rules! solve_ck {
    ($comm:expr, $p:expr, $opts:expr, $ck:expr) => {{
        let mut p = $p;
        match $ck {
            None => solve($comm, &mut p, $opts).map_err(e2s)?,
            Some(ck) => {
                let start = ck.start($comm)?;
                solve_resumable($comm, &mut p, $opts, start, |_, c, step| ck.write(c, step))
                    .map_err(e2s)?
            }
        }
    }};
}

struct Driver {
    root: PathBuf,
    out_dir: PathBuf,
    xdir: String,
    me: usize,
    np: usize,
    method: String,
    seed: u64,
    threads: usize,
    /// a partitioned variant (`block_sorted`, `original`) instead of the whole files
    variant: Option<String>,
    /// cross-process checkpointing
    ckpt: Option<CkptEnv>,
}

impl Driver {
    fn file(&self, j: &Json) -> R<PathBuf> {
        Ok(self.root.join(j.at("file")?.str()?))
    }

    /// This PE's rows (even layout) of A and B, and of the block map: from the whole files, or reassembled from a
    /// partitioned variant (`data/part/<case>/<variant>/`, any P).
    #[allow(clippy::type_complexity)]
    fn load<S: Scalar + NpzScalar>(
        &self,
        cs: &Case,
        range: std::ops::Range<u64>,
    ) -> R<(CsrMatrix<S>, Option<CsrMatrix<S>>, Option<Vec<u64>>)> {
        let c = cs.c;
        let inputs = c.at("inputs")?;
        let n = c.at("n")?.num()? as u64;
        let Some(variant) = &self.variant else {
            let (na, la) = csr_rows::<S>(&self.file(inputs.at("A")?)?, range.clone())?;
            if na != n {
                return Err(format!("{}: A has {na} rows, the case says {n}", cs.id));
            }
            let lb = match inputs.get("B").filter(|b| !matches!(b, Json::Null)) {
                None => None,
                Some(bj) => {
                    let (nb, lb) = csr_rows::<S>(&self.file(bj)?, range.clone())?;
                    if nb != n {
                        return Err(format!("{}: B has {nb} rows", cs.id));
                    }
                    Some(lb)
                }
            };
            return Ok((la, lb, None));
        };
        let dir = self
            .root
            .join("runs/hpc/oracles/s1/data/part")
            .join(&cs.id)
            .join(variant);
        let man = read_json(&dir.join("manifest.json"))?;
        let map: Vec<u64> = man
            .at("block_map")?
            .nums()?
            .iter()
            .map(|&v| v as u64)
            .collect();
        if map.len() as u64 != n {
            return Err(format!("{}: block_map has {} rows", cs.id, map.len()));
        }
        let mut mats: Vec<CsrMatrix<S>> = Vec::new();
        for which in ["A", "B"] {
            let mut rows: Vec<(u64, Vec<u32>, Vec<S>)> = Vec::new();
            for pj in man.at("parts")?.arr()? {
                let f = self.file(pj.at(which)?)?;
                let part = read_part::<S>(&f)?;
                for (li, &g) in part.rows.iter().enumerate() {
                    if range.contains(&g) {
                        let r = part.csr.indptr[li] as usize..part.csr.indptr[li + 1] as usize;
                        rows.push((
                            g,
                            part.csr.indices[r.clone()].to_vec(),
                            part.csr.vals[r].to_vec(),
                        ));
                    }
                }
            }
            rows.sort_by_key(|r| r.0);
            if rows.len() as u64 != range.end - range.start
                || rows
                    .iter()
                    .enumerate()
                    .any(|(i, r)| r.0 != range.start + i as u64)
            {
                return Err(format!("{}: the parts do not cover this PE's rows", cs.id));
            }
            let mut m = CsrMatrix {
                nrows: rows.len(),
                ncols: n as usize,
                indptr: vec![0],
                indices: Vec::new(),
                vals: Vec::new(),
            };
            for (_, c, v) in rows {
                m.indices.extend(c);
                m.vals.extend(v);
                m.indptr.push(m.indices.len() as u64);
            }
            mats.push(m);
        }
        let lb = mats.pop();
        let la = mats.pop().ok_or("no A")?;
        Ok((
            la,
            lb,
            Some(map[range.start as usize..range.end as usize].to_vec()),
        ))
    }

    fn run_case<S: Scalar + NpzScalar + BlockElem>(
        &self,
        comm: &mut TeamComm,
        cs: &Case,
    ) -> R<Json> {
        let c = cs.c;
        let n = c.at("n")?.num()? as u64;
        let k = c.at("k")?.num()? as usize;
        let eta = c.at("eta")?.num()?;
        let tau = c.at("tau")?.num()?;
        let part = Partition::equal(n, self.np).map_err(e2s)?;
        let range = part.range(self.me);
        let herm = OpProps::GENERAL.with_hermitian(true);
        let (la, lb, map) = self.load::<S>(cs, range.clone())?;
        let mut a =
            CsrOperator::from_local_rows(comm, part.clone(), part.clone(), la, herm, MAX_WIDTH)
                .map_err(e2s)?;
        let opts = EigOpts::new(k, ResidualTol::Absolute(eta))
            .with_method(method_of(&self.method)?)
            .with_kernel(Some(KernelTol::Absolute(tau)))
            .with_seed(self.seed)
            .with_par(self.threads > 1);
        let mut extra: Vec<(&str, Json)> = Vec::new();
        let mut ck = match &self.ckpt {
            Some(env) => Some(CkRun::open(comm, env, &cs.id, &opts, range.clone(), n)?),
            None => None,
        };
        let t0 = Instant::now();
        let out = match lb {
            None => solve_ck!(comm, Problem::standard(&mut a), &opts, ck.as_mut()),
            Some(lb) => {
                let spd = !matches!(c.get("B_singular"), Some(Json::Bool(true)));
                let mut b = CsrOperator::from_local_rows(
                    comm,
                    part.clone(),
                    part.clone(),
                    lb,
                    herm.with_positive_definite(spd),
                    MAX_WIDTH,
                )
                .map_err(e2s)?;
                // M = T^H A T by components, and by the explicit block map when there is one: the same bits, and
                // (by the hash) independent of P and of the row order of the variant
                if let Ok(mut br) = BlockReduction::new(comm, &b, None, 64, None) {
                    let m = br.reduce(comm, &a).map_err(e2s)?;
                    let h = m.identity_entries()[0].1.clone();
                    if let Some(map) = &map {
                        let mut bm =
                            BlockReduction::new(comm, &b, Some(map), 64, None).map_err(e2s)?;
                        let mm = bm.reduce(comm, &a).map_err(e2s)?;
                        let hm = mm.identity_entries()[0].1.clone();
                        if hm != h || bm.block_ranks() != br.block_ranks() {
                            return Err(format!("{}: the block map gives another M", cs.id));
                        }
                    }
                    if self.me == 0 {
                        println!("DIGEST s1-m {} {h}", cs.id);
                    }
                    extra.push(("m_hash", Json::Str(h)));
                    extra.push(("ker_b_ratio", Json::f(br.ker_b_ratio().unwrap_or(0.0))));
                }
                let kind = if spd {
                    lamellar_solvers::eigen::BKind::Spd
                } else {
                    lamellar_solvers::eigen::BKind::Semidefinite
                };
                if self.method == "lobpcg" && c.get("block_structure").is_some() {
                    // W1: block-Jacobi of A + delta B on B's blocks (this PE's part of them)
                    let delta: f64 = std::env::var("S1_BJ_DELTA")
                        .ok()
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(1.0);
                    let mut bj =
                        BlockJacobi::new(&a, Some(&b), map.as_deref(), 64, delta).map_err(e2s)?;
                    extra.push(("bj_delta", Json::f(delta)));
                    extra.push(("bj_singular_blocks", Json::i(bj.singular_blocks() as i64)));
                    solve_ck!(
                        comm,
                        Problem::pencil(&mut a, &mut b, kind).with_precond(&mut bj),
                        &opts,
                        ck.as_mut()
                    )
                } else {
                    solve_ck!(
                        comm,
                        Problem::pencil_csr(&mut a, &mut b, kind),
                        &opts,
                        ck.as_mut()
                    )
                }
            }
        };
        let secs = t0.elapsed().as_secs_f64();
        if let Some(c) = &ck
            && self.me == 0
        {
            println!("CKPT case {} wrote {} checkpoints", cs.id, c.written);
        }
        let x = out.result.x().ok_or("no vectors")?;
        let xl = x.local();
        let local: Vec<S> = xl.as_slice().ok_or("X is not contiguous")?.to_vec();
        let (re, im) = gather(comm, n as usize, k, range.start as usize, &local)?;
        let rel = format!("{}/{}.npy", self.xdir, cs.id);
        if self.me == 0 {
            write_npy(
                &self.out_dir.join(&rel),
                n as usize,
                k,
                &re,
                (!S::IS_REAL).then_some(im.as_slice()),
            )?;
        }
        let ct = &out.stats.counts;
        let mut fields = vec![
            ("eigenvalues", Json::list(&out.result.values)),
            ("X", Json::obj_of(vec![("npy", Json::Str(rel))])),
            (
                "kernel_dim",
                out.result
                    .kernel_dim
                    .map_or(Json::Null, |d| Json::i(d as i64)),
            ),
            ("residuals", Json::list(&out.result.residuals)),
            ("matvecs", Json::i(ct.products_a as i64)),
            ("matvecs_b", Json::i(ct.products_b as i64)),
            ("iterations", Json::i(ct.iterations as i64)),
            ("block", Json::i(ct.block as i64)),
            ("growths", Json::i(ct.growths as i64)),
            ("bound_raises", Json::i(ct.bound_raises as i64)),
            ("tsqr_calls", Json::i(ct.tsqr_calls as i64)),
            (
                "route",
                Json::Str(ct.route.map_or("none".into(), |r| format!("{r:?}"))),
            ),
            ("max_residual_over_eta", Json::f(ct.max_residual / eta)),
            (
                "kernel_margin",
                out.result.kernel_margin.map_or(Json::Null, Json::f),
            ),
            ("seconds", Json::f(secs)),
        ];
        if self.ckpt.is_some() {
            let bits: Vec<String> = counts_entries(ct)
                .into_iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            fields.push(("counts_bits", Json::Str(bits.join(","))));
            fields.push(("resumed", Json::Bool(out.resumed)));
        }
        fields.extend(extra);
        if self.variant.as_deref() == Some("block_sorted") {
            fields.push(("layout", Json::Str("block_sorted".into())));
        }
        if let Some(r) = &out.result.block_ranks {
            fields.push((
                "block_ranks",
                Json::Arr(r.iter().map(|&v| Json::i(v as i64)).collect()),
            ));
        }
        Ok(Json::obj_of(fields))
    }
}

pub fn run(comm: &mut TeamComm, args: &[String]) -> R<()> {
    let root = PathBuf::from(args.first().ok_or("needs the oracle repository root")?);
    let outp = PathBuf::from(args.get(1).ok_or("needs the results path")?);
    let method = args.get(2).cloned().unwrap_or_else(|| "auto".into());
    method_of(&method)?;
    let sel = args.get(3).cloned().unwrap_or_else(|| "standard".into());
    let threads: usize = std::env::var("S1_RAYON_THREADS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    let seed: u64 = std::env::var("S1_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build_global()
        .map_err(e2s)?;
    let (me, np) = (comm.rank(), comm.size());
    let stem = outp
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("results")
        .to_string();
    let out_dir = outp
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let dr = Driver {
        root: root.clone(),
        out_dir,
        xdir: format!("{stem}-X"),
        me,
        np,
        method: method.clone(),
        seed,
        threads,
        variant: sel.strip_prefix("part-").map(str::to_string),
        ckpt: std::env::var("S1_CKPT_DIR").ok().map(|d| CkptEnv {
            dir: PathBuf::from(d),
            abort_at: std::env::var("S1_CKPT_ABORT")
                .ok()
                .and_then(|s| s.parse().ok()),
            resume: std::env::var("S1_CKPT_RESUME").is_ok_and(|v| v == "1"),
        }),
    };
    let base = root.join("runs/hpc/oracles/s1/reference");
    let refs = [
        read_json(&base.join("physics.json"))?,
        read_json(&base.join("synthetic.json"))?,
    ];
    let mut cases: Vec<Case> = Vec::new();
    for r in &refs {
        for (id, c) in r.at("cases")?.obj()? {
            let pencil = c
                .at("inputs")?
                .get("B")
                .is_some_and(|b| !matches!(b, Json::Null));
            let take = match sel.as_str() {
                _ if dr.variant.is_some() => {
                    root.join("runs/hpc/oracles/s1/data/part").join(id).is_dir()
                }
                "all" => true,
                "standard" => !pencil,
                "pencil" => pencil,
                list => list.split(',').any(|s| s == id),
            };
            if take {
                cases.push(Case { id: id.clone(), c });
            }
        }
    }
    let env = |k: &str| std::env::var(k).unwrap_or_else(|_| "unknown".into());
    let imp = Json::obj_of(vec![
        ("name", Json::Str("lamellar-solvers eigen".into())),
        ("precision", Json::Str("f64".into())),
        ("lamellar_commit", Json::Str(env("S1_COMMIT"))),
        ("provider", Json::Str(env("S1_PROVIDER"))),
        ("pes", Json::i(np as i64)),
        ("threads", Json::i(threads as i64)),
        ("lamellar_threads", Json::Str(env("LAMELLAR_THREADS"))),
        ("method", Json::Str(method.clone())),
        ("block", Json::Str("auto: k + max(8, k/4)".into())),
        ("seed", Json::i(seed as i64)),
    ]);
    let mut results: Vec<(String, Json)> = Vec::new();
    let t0 = Instant::now();
    let mut failed = 0usize;
    for cs in &cases {
        let complex = matches!(cs.c.get("complex"), Some(Json::Bool(true)));
        let tc = Instant::now();
        let r = if complex {
            dr.run_case::<c64>(comm, cs)
        } else {
            dr.run_case::<f64>(comm, cs)
        };
        match r {
            Ok(j) => {
                if me == 0 {
                    println!("  {}: ok in {:.2}s", cs.id, tc.elapsed().as_secs_f64());
                }
                results.push((cs.id.clone(), j));
            }
            Err(e) => {
                failed += 1;
                if me == 0 {
                    println!("  {}: ERROR {e}", cs.id);
                }
            }
        }
    }
    if me == 0 {
        let mut s = String::new();
        Json::Obj(vec![
            ("implementation".into(), imp),
            ("results".into(), Json::Obj(results)),
        ])
        .write(&mut s);
        let tmp = outp.with_extension("partial");
        std::fs::write(&tmp, s).map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &outp).map_err(|e| format!("{}: {e}", outp.display()))?;
        println!(
            "  s1-oracle: {} cases ({failed} errors), method {method}, {np} PEs, {:.2}s",
            cases.len(),
            t0.elapsed().as_secs_f64()
        );
    }
    if failed > 0 {
        return Err(format!("{failed} cases failed"));
    }
    Ok(())
}
