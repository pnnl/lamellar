//! `mg_bench`: geometric multigrid h-scaling (weak and strong) for the 3-D Poisson problem `-Δ_h u = b` (FD2, zero
//! Dirichlet), the pde GMG hierarchy (`lamellar_pde::mg`) under the solvers V-cycle (`linear::mg::Multigrid`).
//!
//! Each level is wrapped in a timer, so the record splits the V-cycle per level into smoothing, residual,
//! restriction, prolongation and the coarsest level's sweeps, with each level's halo exchanges (count, and the
//! pack, synchronization and get-wait seconds of the operator's and the transfers' halos) and its local sizes. The
//! solve runs to a fixed relative residual (`tol`), stationary (`x += V(b - A x)`) or as V-cycle preconditioned CG
//! (`krylov=cg`, damped Jacobi, HPD cycle). The residual is recomputed after the solve and checked against `tol`, so
//! a timing never comes from a wrong answer; `check=1` also compares four V-cycles bitwise with the serial hierarchy
//! of the same levels (small grids). One `BENCH {...}` line per repetition on PE 0.
//!
//! ```text
//! mg_bench [key=value ...] -- <launcher options>
//!   local=L     weak scaling: L points per PE per dimension (grid n_d = L p_d - 1 on the most cubic p of the PEs)
//!   n=N         strong scaling: an N^3 grid (N odd; 2^k - 1 coarsens fully), the balanced decomposition
//!   smoother=rb|jacobi|cheb  (cheb: cheb_deg=2 cheb_lo=0.1 cheb_hi=1.1 cheb_steps=10 cheb_bound=lanczos|power)
//!   coarse=50  pre=2  post=2  levels=20  tol=1e-8  maxcyc=60  reps=2  krylov=none|cg
//!   par=T       rayon threads for the stencil interiors (default 1: serial)   check=0|1
//!   agg=0|1     coarse-level agglomeration (GmgOpts::agglomerate), min_local=512 target_local=512 (the library's
//!               defaults); the bench's own default is agg=0 direct=0, the opt-out, so that `agg` is explicit
//!   direct=N    direct coarsest solve on one PE up to N points (GmgOpts::coarse_direct; default 0, off)
//!   sweep=C,..  one process, `reps` rounds of every configuration in turn (interleaved): `off` (agg=0 direct=0) or
//!               `T:M` (agg=1, target_local=T, min_local=M, direct=N or 512); a fresh hierarchy per run, and every
//!               BENCH line gains `"cfg"` and `"srep"`
//! ```

#![allow(clippy::neg_cmp_op_on_partial_ord, clippy::manual_div_ceil)]

use lamellar::LamellarWorld;
use lamellar_pde::bc::Homogeneous;
use lamellar_pde::grid::{
    Boundary, BoxDecomp, Grid, GridLayout, factorizations, field, gather_grid,
};
use lamellar_pde::halo::{GridHaloOpts, HaloStats};
use lamellar_pde::mg::{
    AggLevel, Agglomeration, Chebyshev, ChebyshevBound, GmgOpts, LevelOp, Smoother,
    agglomerated_levels, serial_hierarchy,
};
use lamellar_pde::stencil::{Laplacian, StencilOperator};
use lamellar_solvers::comm::{Comm, ReduceOp, TeamComm};
use lamellar_solvers::layout::DistOperator;
use lamellar_solvers::linear::mg::{Hierarchy, Level, MgOpts, Multigrid};
use lamellar_solvers::linear::{LinearOperator, LinearOpts, OpProps, Preconditioner, Shifted, cg};
use lamellar_solvers::seed;
use std::collections::HashMap;
use std::convert::Infallible;
use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::time::Instant;

type Lap = Shifted<f64, StencilOperator<f64, Laplacian<3>, Homogeneous, 3>>;

/// Halo counters as plain numbers (sums of several halos, differences of snapshots).
#[derive(Clone, Copy, Debug, Default)]
struct Hs {
    ex: u64,
    bytes: u64,
    pack: f64,
    sync: f64,
    wait: f64,
}

impl Hs {
    fn of(s: &HaloStats) -> Self {
        Self {
            ex: s.exchanges,
            bytes: s.bytes_fetched,
            pack: s.t_pack,
            sync: s.t_sync,
            wait: s.t_wait,
        }
    }
    fn add(self, o: Self) -> Self {
        Self {
            ex: self.ex + o.ex,
            bytes: self.bytes + o.bytes,
            pack: self.pack + o.pack,
            sync: self.sync + o.sync,
            wait: self.wait + o.wait,
        }
    }
    fn sub(self, o: Self) -> Self {
        Self {
            ex: self.ex - o.ex,
            bytes: self.bytes - o.bytes,
            pack: self.pack - o.pack,
            sync: self.sync - o.sync,
            wait: self.wait - o.wait,
        }
    }
}

/// The `-Δ_h` operator of a level, recording its halo counters after every apply.
struct TimedOp {
    inner: Lap,
    halo: Arc<Mutex<Hs>>,
}

impl DistOperator for TimedOp {
    fn global_len(&self) -> u64 {
        self.inner.global_len()
    }
    fn local_range(&self) -> Range<u64> {
        self.inner.local_range()
    }
}

impl LinearOperator<f64> for TimedOp {
    type Error = Infallible;
    fn apply(&mut self, x: &[f64], y: &mut [f64]) -> Result<(), Infallible> {
        self.inner.apply(x, y)?;
        if let (Some(s), Ok(mut h)) = (self.inner.op.halo_stats(1), self.halo.lock()) {
            *h = Hs::of(s);
        }
        Ok(())
    }
    fn properties(&self) -> OpProps {
        self.inner.properties()
    }
    fn diagonal(&self, d: &mut [f64]) -> Option<()> {
        self.inner.diagonal(d)
    }
}

/// Seconds and calls of one level.
#[derive(Clone, Copy, Debug, Default)]
struct Times {
    smooth: f64,
    coarse: f64,
    resid: f64,
    restrict: f64,
    prolong: f64,
    smooth_calls: u64,
    sweeps: u64,
}

/// A pde grid level with its wall times.
struct TimedLevel {
    inner: AggLevel<3>,
    coarsest: bool,
    t: Arc<Mutex<Times>>,
}

impl TimedLevel {
    fn rec(&self, f: impl FnOnce(&mut Times)) {
        if let Ok(mut t) = self.t.lock() {
            f(&mut t);
        }
    }
}

impl DistOperator for TimedLevel {
    fn global_len(&self) -> u64 {
        self.inner.global_len()
    }
    fn local_range(&self) -> Range<u64> {
        self.inner.local_range()
    }
}

impl Level<f64> for TimedLevel {
    type Error = Infallible;
    fn apply(&mut self, x: &[f64], y: &mut [f64]) -> Result<(), Infallible> {
        let t0 = Instant::now();
        self.inner.apply(x, y)?;
        let dt = t0.elapsed().as_secs_f64();
        self.rec(|t| t.resid += dt);
        Ok(())
    }
    fn smooth(
        &mut self,
        b: &[f64],
        x: &mut [f64],
        sweeps: u32,
        pre: bool,
    ) -> Result<(), Infallible> {
        let t0 = Instant::now();
        self.inner.smooth(b, x, sweeps, pre)?;
        let dt = t0.elapsed().as_secs_f64();
        let c = self.coarsest;
        self.rec(|t| {
            if c {
                t.coarse += dt;
            } else {
                t.smooth += dt;
            }
            t.smooth_calls += 1;
            t.sweeps += u64::from(sweeps);
        });
        Ok(())
    }
    fn restrict(&mut self, r: &[f64], rc: &mut [f64]) -> Result<(), Infallible> {
        let t0 = Instant::now();
        self.inner.restrict(r, rc)?;
        let dt = t0.elapsed().as_secs_f64();
        self.rec(|t| t.restrict += dt);
        Ok(())
    }
    fn prolong_add(&mut self, e: &[f64], x: &mut [f64]) -> Result<(), Infallible> {
        let t0 = Instant::now();
        self.inner.prolong_add(e, x)?;
        let dt = t0.elapsed().as_secs_f64();
        self.rec(|t| t.prolong += dt);
        Ok(())
    }
    fn coarse_len(&self) -> usize {
        self.inner.coarse_len()
    }
    fn properties(&self) -> OpProps {
        self.inner.properties()
    }
}

/// The per-level probes kept outside the hierarchy.
struct Probe {
    n: [u64; 3],
    pes: [usize; 3],
    local: usize,
    direct: bool,
    t: Arc<Mutex<Times>>,
    op_halo: Arc<Mutex<Hs>>,
    /// the transfer halos' counters (the level copies them out after every transfer)
    xfer_halo: Arc<Mutex<Hs>>,
}

/// Options of a run.
#[derive(Clone, Debug)]
struct Opts {
    local: Option<u64>,
    n: Option<u64>,
    smoother: Smoother,
    coarse: u32,
    pre: u32,
    post: u32,
    levels: usize,
    tol: f64,
    maxcyc: usize,
    reps: usize,
    cg: bool,
    par: usize,
    check: bool,
    agg: Option<Agglomeration>,
    direct: usize,
    /// `sweep=`: (name, agglomeration, coarse_direct) per configuration
    sweep: Vec<(String, Option<Agglomeration>, usize)>,
}

fn parse(args: &[String]) -> Result<Opts, String> {
    let kv: HashMap<&str, &str> = args.iter().filter_map(|a| a.split_once('=')).collect();
    let get = |k: &str| kv.get(k).copied();
    let num = |k: &str, d: f64| -> Result<f64, String> {
        get(k).map_or(Ok(d), |v| v.parse().map_err(|_| format!("bad {k}={v}")))
    };
    let cg = get("krylov") == Some("cg");
    let smoother = match get("smoother").unwrap_or(if cg { "jacobi" } else { "rb" }) {
        "rb" => Smoother::RedBlack,
        "jacobi" => Smoother::Jacobi { omega: 0.8 },
        "cheb" => Smoother::Chebyshev(
            Chebyshev::default()
                .with_degree(num("cheb_deg", 2.0)? as u32)
                .with_interval(num("cheb_lo", 0.1)?, num("cheb_hi", 1.1)?)
                .with_steps(num("cheb_steps", 10.0)? as u32)
                .with_bound(match get("cheb_bound").unwrap_or("lanczos") {
                    "lanczos" => ChebyshevBound::Lanczos,
                    "power" => ChebyshevBound::Power,
                    b => return Err(format!("cheb_bound {b}: lanczos | power")),
                }),
        ),
        s => return Err(format!("smoother {s}: rb | jacobi | cheb")),
    };
    if cg && smoother == Smoother::RedBlack {
        return Err("krylov=cg needs smoother=jacobi or cheb (an HPD cycle)".into());
    }
    let mut o = Opts {
        local: get("local")
            .map(|v| v.parse())
            .transpose()
            .map_err(|_| "bad local")?,
        n: get("n")
            .map(|v| v.parse())
            .transpose()
            .map_err(|_| "bad n")?,
        smoother,
        coarse: num("coarse", 50.0)? as u32,
        pre: num("pre", 2.0)? as u32,
        post: num("post", 2.0)? as u32,
        levels: num("levels", 20.0)? as usize,
        tol: num("tol", 1e-8)?,
        maxcyc: num("maxcyc", 60.0)? as usize,
        reps: num("reps", 2.0)? as usize,
        cg,
        par: num("par", 1.0)? as usize,
        check: num("check", 0.0)? != 0.0,
        agg: (num("agg", 0.0)? != 0.0).then(|| {
            Agglomeration::default()
                .with_min_local(num("min_local", 512.0).unwrap_or(512.0) as usize)
                .with_target_local(num("target_local", 512.0).unwrap_or(512.0) as usize)
        }),
        direct: num("direct", 0.0)? as usize,
        sweep: Vec::new(),
    };
    if let Some(sw) = get("sweep") {
        let dir = if o.direct > 0 { o.direct } else { 512 };
        for c in sw.split(',') {
            if c == "off" {
                o.sweep.push((c.to_string(), None, 0));
                continue;
            }
            let (t, m) = c
                .split_once(':')
                .ok_or_else(|| format!("sweep: {c} is not off or T:M"))?;
            let (t, m): (usize, usize) = (
                t.parse().map_err(|_| format!("sweep: bad target {t}"))?,
                m.parse().map_err(|_| format!("sweep: bad min_local {m}"))?,
            );
            let a = Agglomeration::default()
                .with_target_local(t)
                .with_min_local(m);
            o.sweep.push((c.to_string(), Some(a), dir));
        }
    }
    if o.local.is_some() == o.n.is_some() {
        return Err("give exactly one of local=L (weak) or n=N (strong)".into());
    }
    Ok(o)
}

/// The most cubic factorization of `np` (smallest largest factor, then smallest surface).
fn cubic(np: usize) -> [usize; 3] {
    let mut f = factorizations::<3>(np);
    f.sort_by_key(|p| {
        let mx = *p.iter().max().unwrap_or(&1);
        (
            mx,
            p[0] * p[1] + p[1] * p[2] + p[0] * p[2],
            std::cmp::Reverse(p[0]),
        )
    });
    f.first().copied().unwrap_or([np, 1, 1])
}

fn grid_and_decomp(o: &Opts, np: usize) -> Result<(Grid<3>, BoxDecomp<3>), String> {
    let e2s = |e: lamellar_pde::PdeLocalError| e.to_string();
    if let Some(l) = o.local {
        let p = cubic(np);
        let n: [u64; 3] = std::array::from_fn(|d| l * p[d] as u64 - 1);
        // the same spacing h = 1 / (n_0 + 1) in every dimension
        let h = 1.0 / (n[0] + 1) as f64;
        let hi: [f64; 3] = std::array::from_fn(|d| (n[d] + 1) as f64 * h);
        let g = Grid::new(n, [0.0; 3], hi, [Boundary::Dirichlet; 3]).map_err(e2s)?;
        Ok((g, BoxDecomp::new(p)))
    } else {
        let n = o.n.unwrap_or(127);
        let g = Grid::<3>::cube(n, 0.0, 1.0, Boundary::Dirichlet).map_err(e2s)?;
        let dec = BoxDecomp::balanced(&g, np, 1).map_err(e2s)?;
        Ok((g, dec))
    }
}

fn lap_op(
    team: &Arc<lamellar::LamellarTeam>,
    g: &Grid<3>,
    dec: &BoxDecomp<3>,
    par: bool,
) -> Result<Lap, lamellar_pde::PdeError<Infallible>> {
    let op = StencilOperator::new(
        team,
        g.clone(),
        dec.clone(),
        Laplacian::fd2(g),
        Homogeneous,
        GridHaloOpts::default(),
    )?
    .with_par(par);
    Ok(Shifted::new(op, -1.0, 0.0))
}

fn serial_op(g: &Grid<3>) -> Result<LevelOp, lamellar_pde::PdeLocalError> {
    Ok(Box::new(Shifted::new(
        StencilOperator::serial(g.clone(), Laplacian::fd2(g), Homogeneous)?,
        -1.0,
        0.0,
    )))
}

/// Wrap the levels in timers: the hierarchy and the probes, finest first.
fn timed_hierarchy(
    team: &Arc<lamellar::LamellarTeam>,
    g: &Grid<3>,
    dec: &BoxDecomp<3>,
    gopts: &GmgOpts,
    par: bool,
) -> Result<(Hierarchy<f64, Infallible>, Vec<Probe>), String> {
    let e2s = |e: &dyn std::fmt::Display| e.to_string();
    let mut op_halos = Vec::new();
    let mut shapes = Vec::new();
    // build is called for the levels this PE takes part in (a prefix of the levels: PE 0 takes part in all)
    let levels = agglomerated_levels(team, g, dec, gopts, |t, g, d| {
        let halo = Arc::new(Mutex::new(Hs::default()));
        op_halos.push(halo.clone());
        shapes.push((g.n, d.pes));
        let inner = match t {
            Some(t) => lap_op(t, g, d, par)?,
            None => Shifted::new(
                StencilOperator::serial(g.clone(), Laplacian::fd2(g), Homogeneous)?,
                -1.0,
                0.0,
            ),
        };
        Ok(Box::new(TimedOp { inner, halo }) as LevelOp)
    })
    .map_err(|e| e2s(&e))?;
    let nl = levels.len();
    let mut probes = Vec::new();
    let mut boxed: Vec<Box<dyn Level<f64, Error = Infallible>>> = Vec::new();
    for (l, lev) in levels.into_iter().enumerate() {
        let t = Arc::new(Mutex::new(Times::default()));
        let xfer = Arc::new(Mutex::new(Hs::default()));
        probes.push(Probe {
            n: shapes.get(l).map_or([0; 3], |s| s.0),
            pes: shapes.get(l).map_or([0; 3], |s| s.1),
            local: lev.local_len(),
            direct: lev.member().is_some_and(|m| m.is_direct()),
            t: t.clone(),
            op_halo: op_halos.get(l).cloned().unwrap_or_default(),
            xfer_halo: xfer.clone(),
        });
        boxed.push(Box::new(XferProbe {
            lev: TimedLevel {
                inner: lev,
                coarsest: l + 1 == nl,
                t,
            },
            xfer,
        }));
    }
    let h = Hierarchy::new(boxed).map_err(|e| e2s(&e))?;
    Ok((h, probes))
}

/// A [`TimedLevel`] that also copies its transfer halos' counters out after each transfer.
struct XferProbe {
    lev: TimedLevel,
    xfer: Arc<Mutex<Hs>>,
}

impl XferProbe {
    fn snap(&self) {
        let Some(m) = self.lev.inner.member() else {
            return;
        };
        if let (Some((f, c)), Ok(mut x)) = (m.transfer_halo_stats(), self.xfer.lock()) {
            let mut h = Hs::of(f).add(c.map(Hs::of).unwrap_or_default());
            if let Some((d, u)) = m.agglomerate_stats() {
                h = h.add(Hs::of(d)).add(Hs::of(u));
            }
            *x = h;
        } else if let (Some((d, u)), Ok(mut x)) = (m.agglomerate_stats(), self.xfer.lock()) {
            *x = Hs::of(d).add(Hs::of(u));
        }
    }
}

impl DistOperator for XferProbe {
    fn global_len(&self) -> u64 {
        self.lev.global_len()
    }
    fn local_range(&self) -> Range<u64> {
        self.lev.local_range()
    }
}

impl Level<f64> for XferProbe {
    type Error = Infallible;
    fn apply(&mut self, x: &[f64], y: &mut [f64]) -> Result<(), Infallible> {
        self.lev.apply(x, y)
    }
    fn smooth(
        &mut self,
        b: &[f64],
        x: &mut [f64],
        sweeps: u32,
        pre: bool,
    ) -> Result<(), Infallible> {
        self.lev.smooth(b, x, sweeps, pre)
    }
    fn restrict(&mut self, r: &[f64], rc: &mut [f64]) -> Result<(), Infallible> {
        self.lev.restrict(r, rc)?;
        self.snap();
        Ok(())
    }
    fn prolong_add(&mut self, e: &[f64], x: &mut [f64]) -> Result<(), Infallible> {
        self.lev.prolong_add(e, x)?;
        self.snap();
        Ok(())
    }
    fn coarse_len(&self) -> usize {
        self.lev.coarse_len()
    }
    fn properties(&self) -> OpProps {
        self.lev.properties()
    }
}

/// A snapshot of every probe.
fn snapshot(p: &[Probe]) -> Vec<(Times, Hs, Hs)> {
    p.iter()
        .map(|q| {
            (
                q.t.lock().map(|t| *t).unwrap_or_default(),
                q.op_halo.lock().map(|t| *t).unwrap_or_default(),
                q.xfer_halo.lock().map(|t| *t).unwrap_or_default(),
            )
        })
        .collect()
}

fn norm2<C: Comm>(comm: &mut C, v: &[f64]) -> Result<f64, String> {
    let mut s = [v.iter().map(|x| x * x).sum::<f64>()];
    comm.allreduce_sum(&mut s).map_err(|e| e.to_string())?;
    Ok(s[0].sqrt())
}

/// Max over PEs of nonnegative seconds (as nanoseconds).
fn max_s<C: Comm>(comm: &mut C, v: &[f64]) -> Result<Vec<f64>, String> {
    let mut u: Vec<u64> = v.iter().map(|s| (s.max(0.0) * 1e9) as u64).collect();
    comm.allreduce_u64(&mut u, ReduceOp::Max)
        .map_err(|e| e.to_string())?;
    Ok(u.iter().map(|&n| n as f64 * 1e-9).collect())
}

fn fmt_arr<T: std::fmt::Display>(v: &[T]) -> String {
    let s: Vec<String> = v.iter().map(|x| x.to_string()).collect();
    format!("[{}]", s.join(","))
}

/// The serial check: four stationary red-black/Jacobi cycles distributed vs serial, bitwise (gathered).
fn check_serial(
    world: &LamellarWorld,
    comm: &mut TeamComm,
    g: &Grid<3>,
    dec: &BoxDecomp<3>,
    (gopts, mopts): (&GmgOpts, &MgOpts),
    b: &[f64],
    lay: &GridLayout<3>,
) -> Result<String, String> {
    let e2s = |e: &dyn std::fmt::Display| e.to_string();
    let team = world.team();
    let (h, _) = timed_hierarchy(&team, g, dec, gopts, false)?;
    let levels = h.len();
    let mut m = Multigrid::new(h, mopts.clone()).map_err(|e| e2s(&e))?;
    let mut a = lap_op(&team, g, dec, false).map_err(|e| e2s(&e))?;
    let x = cycles(&mut a, &mut m, b, 4)?;
    let gx = gather_grid(comm, lay, &x).map_err(|e| e2s(&e))?;
    let gb = gather_grid(comm, lay, b).map_err(|e| e2s(&e))?;
    let (Some(gx), Some(gb)) = (gx, gb) else {
        return Ok(String::new());
    };
    let hs = serial_hierarchy(g, &gopts.clone().with_max_levels(levels), |g, _| {
        serial_op(g)
    })
    .map_err(|e| e2s(&e))?;
    let mut ms = Multigrid::new(hs, mopts.clone()).map_err(|e| e2s(&e))?;
    let mut a1 = serial_op(g).map_err(|e| e2s(&e))?;
    let xs = cycles(&mut *a1, &mut ms, &gb, 4)?;
    let same = gx.iter().zip(&xs).all(|(p, q)| p.to_bits() == q.to_bits());
    let d = gx
        .iter()
        .zip(&xs)
        .map(|(p, q)| (p - q).abs())
        .fold(0.0, f64::max);
    Ok(format!(
        "\"serial_levels\":{levels},\"serial_bitwise\":{same},\"serial_maxdiff\":{d:e}"
    ))
}

/// `k` stationary cycles from 0 (no norms).
fn cycles<A: LinearOperator<f64, Error = Infallible> + ?Sized>(
    a: &mut A,
    m: &mut Multigrid<f64, Infallible>,
    b: &[f64],
    k: usize,
) -> Result<Vec<f64>, String> {
    let n = b.len();
    let (mut x, mut r, mut z) = (vec![0.0; n], b.to_vec(), vec![0.0; n]);
    for _ in 0..k {
        let Ok(()) = m.apply_inv(&r, &mut z);
        x.iter_mut().zip(&z).for_each(|(a, b)| *a += b);
        let Ok(()) = a.apply(&x, &mut r);
        r.iter_mut().zip(b).for_each(|(r, b)| *r = b - *r);
    }
    Ok(x)
}

fn run(world: &LamellarWorld, o: &Opts) -> Result<(Vec<String>, bool), String> {
    let e2s = |e: &dyn std::fmt::Display| e.to_string();
    let team = world.team();
    let np = world.num_pes();
    let me = world.my_pe();
    let mut comm = TeamComm::new(&team).map_err(|e| e2s(&e))?;
    let (g, dec) = grid_and_decomp(o, np)?;
    let lay = GridLayout::new(&g, &dec, me).map_err(|e| e2s(&e))?;
    let gopts = GmgOpts::default()
        .with_smoother(o.smoother)
        .with_spd(o.cg)
        .with_max_levels(o.levels)
        .with_agglomerate(o.agg)
        .with_coarse_direct(o.direct);
    let mopts = MgOpts::default()
        .with_sweeps(o.pre, o.post)
        .with_coarse_sweeps(o.coarse)
        .with_hpd(o.cg);
    let par = o.par > 1;
    let mut b = vec![0.0; lay.local_len()];
    field::fill_indexed(&lay, &mut b, |k, _| seed::normal(17, 0, k)).map_err(|e| e2s(&e))?;
    let check = if o.check {
        check_serial(world, &mut comm, &g, &dec, (&gopts, &mopts), &b, &lay)?
    } else {
        String::new()
    };
    comm.barrier().map_err(|e| e2s(&e))?;
    let t0 = Instant::now();
    let (h, probes) = timed_hierarchy(&team, &g, &dec, &gopts, par)?;
    let nl = h.len();
    let mut m = Multigrid::new(h, mopts.clone()).map_err(|e| e2s(&e))?;
    let mut a = lap_op(&team, &g, &dec, par).map_err(|e| e2s(&e))?;
    comm.barrier().map_err(|e| e2s(&e))?;
    let t_setup = t0.elapsed().as_secs_f64();
    // per-level local sizes: max, and min (as the max of the complement)
    let mut sz: Vec<u64> = probes.iter().map(|p| p.local as u64).collect();
    sz.extend(probes.iter().map(|p| u64::MAX - p.local as u64));
    comm.allreduce_u64(&mut sz, ReduceOp::Max)
        .map_err(|e| e2s(&e))?;
    let lmax = sz[..nl].to_vec();
    let lmin: Vec<u64> = sz[nl..].iter().map(|v| u64::MAX - v).collect();
    let zero_pes = {
        let mut z: Vec<u64> = probes.iter().map(|p| u64::from(p.local == 0)).collect();
        comm.allreduce_u64(&mut z, ReduceOp::Sum)
            .map_err(|e| e2s(&e))?;
        z
    };
    // warm-up: one cycle and one apply (the halos' first exchanges, lazily built column halos)
    {
        let mut z = vec![0.0; b.len()];
        let Ok(()) = m.apply_inv(&b, &mut z);
        let Ok(()) = a.apply(&z, &mut vec![0.0; b.len()]);
    }
    let bnorm = norm2(&mut comm, &b)?;
    let mut out = Vec::new();
    let mut all_ok = true;
    for rep in 0..o.reps {
        let s0 = snapshot(&probes);
        let a0 = a.op.halo_stats(1).map(Hs::of).unwrap_or_default();
        comm.barrier().map_err(|e| e2s(&e))?;
        let t1 = Instant::now();
        let mut x = vec![0.0; b.len()];
        let mut hist = Vec::new();
        let mut t_v = 0.0;
        let (cyc, reductions);
        if o.cg {
            let r = cg(
                &mut a,
                &mut m,
                &mut comm,
                &b,
                &mut x,
                &LinearOpts::new(o.tol, o.maxcyc as u64),
            )
            .map_err(|e| e2s(&e))?;
            cyc = r.stats.counts.precond_applies as usize;
            reductions = r.stats.counts.reductions;
            t_v = r.stats.timings.precond;
            hist.push(r.stats.counts.rel_res);
        } else {
            let mut r = b.clone();
            let mut z = vec![0.0; b.len()];
            let mut c = 0;
            let mut red = 1u64; // ||b||
            loop {
                let rn = norm2(&mut comm, &r)?;
                red += 1;
                hist.push(rn / bnorm);
                if rn / bnorm <= o.tol || c >= o.maxcyc || !rn.is_finite() {
                    break;
                }
                let tv = Instant::now();
                let Ok(()) = m.apply_inv(&r, &mut z);
                t_v += tv.elapsed().as_secs_f64();
                x.iter_mut().zip(&z).for_each(|(a, b)| *a += b);
                let Ok(()) = a.apply(&x, &mut r);
                r.iter_mut().zip(&b).for_each(|(r, b)| *r = b - *r);
                c += 1;
            }
            cyc = c;
            reductions = red;
        }
        let wall = t1.elapsed().as_secs_f64();
        // the check: the true residual of x, recomputed (outside the timed region)
        let mut r = vec![0.0; b.len()];
        let Ok(()) = a.apply(&x, &mut r);
        r.iter_mut().zip(&b).for_each(|(r, b)| *r = b - *r);
        let rel = norm2(&mut comm, &r)? / bnorm;
        let ok = rel <= o.tol * 1.0001 && rel.is_finite();
        all_ok &= ok;
        let s1 = snapshot(&probes);
        let a1 = a.op.halo_stats(1).map(Hs::of).unwrap_or_default();
        let outer = a1.sub(a0);
        // per level (this PE), then the max over PEs
        let mut v = Vec::new();
        let mut exs = Vec::new();
        for l in 0..nl {
            let (t0, h0, x0) = s0[l];
            let (t1, h1, x1) = s1[l];
            let hh = h1.sub(h0).add(x1.sub(x0));
            v.extend([
                t1.smooth - t0.smooth,
                t1.coarse - t0.coarse,
                t1.resid - t0.resid,
                t1.restrict - t0.restrict,
                t1.prolong - t0.prolong,
                hh.pack,
                hh.sync,
                hh.wait,
            ]);
            exs.push((hh.ex, hh.bytes, t1.sweeps - t0.sweeps));
        }
        v.extend([wall, t_v, outer.sync + outer.wait + outer.pack]);
        let mx = max_s(&mut comm, &v)?;
        let factor = if cyc > 0 && hist.len() >= 2 {
            (hist[hist.len() - 1] / hist[0]).powf(1.0 / (hist.len() - 1) as f64)
        } else {
            f64::NAN
        };
        let last = if hist.len() >= 2 {
            hist[hist.len() - 1] / hist[hist.len() - 2]
        } else {
            f64::NAN
        };
        if me == 0 {
            let f = |k: usize| -> Vec<String> {
                (0..nl).map(|l| format!("{:.6e}", v[l * 8 + k])).collect()
            };
            let fm = |k: usize| -> Vec<String> {
                (0..nl).map(|l| format!("{:.6e}", mx[l * 8 + k])).collect()
            };
            let levs: Vec<String> = probes
                .iter()
                .enumerate()
                .map(|(l, p)| {
                    format!(
                        "{{\"l\":{l},\"n\":{},\"pes\":{},\"local_min\":{},\"local_max\":{},\"zero_pes\":{},\"halo_ex\":{},\"halo_bytes\":{},\"sweeps\":{},\"direct\":{}}}",
                        fmt_arr(&p.n),
                        fmt_arr(&p.pes),
                        lmin[l],
                        lmax[l],
                        zero_pes[l],
                        exs[l].0,
                        exs[l].1,
                        exs[l].2,
                        p.direct
                    )
                })
                .collect();
            let base = nl * 8;
            let threads = std::env::var("LAMELLAR_THREADS").unwrap_or_default();
            let backend = std::env::var("LAMELLAR_BACKEND").unwrap_or_default();
            let mut s = format!(
                "{{\"case\":\"poisson3d_gmg\",\"mode\":\"{}\",\"rep\":{rep},\"backend\":\"{backend}\",\"pes\":{np},\"threads\":\"{threads}\",\"par\":{},\"n\":{},\"dec\":{},\"points\":{},\"local\":{},\"levels\":{nl},\"smoother\":\"{:?}\",\"pre\":{},\"post\":{},\"coarse_sweeps\":{},\"krylov\":\"{}\",\"agg\":{},\"coarse_direct\":{},\"tol\":{:e},\"cycles\":{cyc},\"rel_res\":{rel:e},\"factor\":{factor:.5},\"factor_last\":{last:.5},\"reductions\":{reductions},\"t_setup\":{t_setup:.6},\"wall\":{:.6},\"wall_max\":{:.6},\"t_vcycles\":{:.6},\"t_vcycles_max\":{:.6},\"t_per_cycle\":{:.6e},\"t_outer_halo\":{:.6e},\"hist\":{},",
                if o.local.is_some() { "weak" } else { "strong" },
                o.par,
                fmt_arr(&g.n),
                fmt_arr(&dec.pes),
                g.n.iter().product::<u64>(),
                lay.local_len(),
                o.smoother,
                o.pre,
                o.post,
                o.coarse,
                if o.cg { "cg" } else { "none" },
                o.agg.map_or("null".to_string(), |a| format!(
                    "{{\"min_local\":{},\"target_local\":{}}}",
                    a.min_local, a.target_local
                )),
                o.direct,
                o.tol,
                wall,
                mx[base],
                t_v,
                mx[base + 1],
                mx[base + 1] / cyc.max(1) as f64,
                mx[base + 2],
                fmt_arr(&hist.iter().map(|h| format!("{h:.4e}")).collect::<Vec<_>>()),
            );
            for (k, name) in [
                "smooth",
                "coarse",
                "resid",
                "restrict",
                "prolong",
                "halo_pack",
                "halo_sync",
                "halo_wait",
            ]
            .iter()
            .enumerate()
            {
                s += &format!(
                    "\"t_{name}\":{},\"t_{name}_max\":{},",
                    fmt_arr(&f(k)),
                    fmt_arr(&fm(k))
                );
            }
            s += &format!("\"level\":[{}],", levs.join(","));
            if !check.is_empty() {
                s += &check;
                s += ",";
            }
            s += &format!("\"passed\":{ok}}}");
            out.push(s);
        }
    }
    Ok((out, all_ok))
}

/// `sweep=`: `reps` rounds, each running every configuration once (a fresh hierarchy per run); the lines are
/// printed as they come.
fn sweep(world: &LamellarWorld, o: &Opts) -> i32 {
    let me = world.my_pe();
    let mut code = 0;
    for srep in 0..o.reps {
        for (name, agg, direct) in &o.sweep {
            let mut oc = o.clone();
            oc.reps = 1;
            oc.agg = *agg;
            oc.direct = *direct;
            oc.sweep.clear();
            match run(world, &oc) {
                Ok((lines, ok)) => {
                    for l in lines {
                        let rest = l.strip_prefix('{').unwrap_or(&l);
                        println!("BENCH {{\"cfg\":\"{name}\",\"srep\":{srep},{rest}");
                    }
                    if !ok {
                        code = 1;
                    }
                }
                Err(e) => {
                    eprintln!("PE {me}: {name}: {e}");
                    return 1;
                }
            }
        }
    }
    code
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).take_while(|a| a != "--").collect();
    let o = match parse(&args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("mg_bench: {e}");
            std::process::exit(2);
        }
    };
    if o.par > 1 {
        // the global pool (the communicator is not Send, so `install` on a local pool is not an option)
        if let Err(e) = rayon::ThreadPoolBuilder::new()
            .num_threads(o.par)
            .build_global()
        {
            eprintln!("mg_bench: rayon pool: {e}");
        }
    }
    let world = lamellar::LamellarWorldBuilder::new().build();
    let me = world.my_pe();
    let code = if o.sweep.is_empty() {
        match run(&world, &o) {
            Ok((lines, ok)) => {
                for l in lines {
                    println!("BENCH {l}");
                }
                i32::from(!ok)
            }
            Err(e) => {
                eprintln!("PE {me}: {e}");
                1
            }
        }
    } else {
        sweep(&world, &o)
    };
    drop(world);
    if code != 0 {
        std::process::exit(code);
    }
}
