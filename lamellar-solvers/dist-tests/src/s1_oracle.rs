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
//! `implementation` block), `S1_SEED` (default 1).

use crate::s1_io::{NpzScalar, csr_rows, read_part, write_npy};
use crate::s4_io::{Json, read_json};
use lamellar_solvers::c64;
use lamellar_solvers::comm::{Comm, TeamComm};
use lamellar_solvers::eigen::{
    BlockJacobi, BlockReduction, ChFsiOpts, EigOpts, KernelTol, LanczosOpts, LobpcgOpts, Method,
    Problem, ResidualTol, solve,
};
use lamellar_solvers::layout::{DistOperator, Partition};
use lamellar_solvers::linear::OpProps;
use lamellar_solvers::scalar::Scalar;
use lamellar_solvers::sparse::{CsrMatrix, CsrOperator};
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
        "lobpcg" => Method::Lobpcg(LobpcgOpts::new()),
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

    fn run_case<S: Scalar + NpzScalar>(&self, comm: &mut TeamComm, cs: &Case) -> R<Json> {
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
        let t0 = Instant::now();
        let out = match lb {
            None => solve(comm, &mut Problem::standard(&mut a), &opts).map_err(e2s)?,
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
                    solve(
                        comm,
                        &mut Problem::pencil(&mut a, &mut b, kind).with_precond(&mut bj),
                        &opts,
                    )
                    .map_err(e2s)?
                } else {
                    solve(comm, &mut Problem::pencil_csr(&mut a, &mut b, kind), &opts)
                        .map_err(e2s)?
                }
            }
        };
        let secs = t0.elapsed().as_secs_f64();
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
