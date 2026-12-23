//! `pde-dist ma-tab IN OUT [nine | wide1 | wide2 | wide3] [bfo | laplace]`: the 2-D Monge-Ampère problem
//! `det D²u = f(x)` on a box with tabulated node data, for external reference cases (an oracle supplies the data; no
//! case constants live here).
//!
//! **Input** (`IN`, whitespace-separated tokens): `box A1 B1 A2 B2`, `intervals N` (the box has `N + 1` nodes per
//! side, boundary included; `N` even so the interior `N - 1` is odd for the GMG cycle), `atol A` (Newton's absolute
//! tolerance on the 2-norm of the residual), then `g` followed by `(N + 1)²` values and `f` followed by `(N + 1)²`
//! values, both at the nodes `(i, j)` in row-major order with `i` along the first coordinate. `f` is read on the
//! interior nodes only, `g` on the boundary nodes (the Dirichlet data, and the boundary values of the output).
//! Optionally `gb K` followed by the Dirichlet data at the `4 K N` boundary points of the box at spacing `h / K`
//! (edge `i = 0` for `j = 0..KN`, edge `i = KN` likewise, then edges `j = 0` and `j = KN` for `i = 1..KN-1`): the
//! wide stencil reads the data where a direction crosses the boundary between nodes (at `h / 2` and `h / 3` offsets
//! for `w <= 3`, so `K = 6`). A boundary read off that lattice is NaN (and fails the solve).
//!
//! **Start.** `laplace`: [`MongeAmpere9::initial_guess`], `Δ_h u = 2 √f`. `bfo` (default): the Poisson iteration of
//! Benamou, Froese and Oberman from that start, `Δ_h u_{k+1} = √((D_xx - D_yy)² + 4 D_xy² + 4 f)` at `u_k`, until the
//! largest change is below `1e-6` (at most 2000 solves). Since `Δ_h u_k = 2 √q_k` (to the PCG tolerance), the
//! right-hand side is `2 √q_{k+1}` with `q_{k+1} = f + (q_k - det D²_h u_k)`, which is the 9-point residual of the
//! start problem: the iteration needs nothing but `initial_guess` and `residual` of a [`MongeAmpere9`] whose `f` is
//! the table `q`. Its fixed points solve the 9-point equations with `Δ_h u > 0`. The same start serves both schemes.
//!
//! **Solve.** Newton-Krylov (backtracking; GMRES with the rediscretized GMG cycle for the 9-point scheme, with
//! `BlockIlu0` for the wide stencil) to `|F|_2 <= atol`, on the balanced decomposition of the PEs, and on PE 0 the
//! same solve serially. **Output** (`OUT`, written by PE 0): `meta` lines, then `u_serial`, `u_dist` (the `(N + 1)²`
//! node values, boundary included) and `res_serial` (the residual `f - det D²_h u` at the `(N - 1)²` interior nodes),
//! each followed by its values. A `DIGEST` line hashes the distributed interior solution.

use super::{Ctx, R, digest, e2s, on_root};
use lamellar_pde::bc::FnData;
use lamellar_pde::disc::monge_ampere::{MaRhs, MongeAmpere9, MongeAmpereWide};
use lamellar_pde::grid::{Boundary, BoxDecomp, Grid, GridLayout, gather_grid};
use lamellar_pde::halo::GridHaloOpts;
use lamellar_pde::mg::GmgOpts;
use lamellar_pde::report::rel_diff;
use lamellar_solvers::SolverError;
use lamellar_solvers::comm::{Comm, ReduceOp, SerialComm};
use lamellar_solvers::linear::mg::MgOpts;
use lamellar_solvers::linear::{BlockIlu0, LinearError, LinearOpts, Preconditioner};
use lamellar_solvers::nonlinear::{NewtonOpts, NonlinearProblem, newton_krylov};
use std::convert::Infallible;
use std::fmt::Write as _;
use std::sync::{Arc, RwLock};
use std::time::Instant;

/// Node values on the `(N + 1)²` vertices of the box, looked up by coordinate.
#[derive(Clone, Debug)]
struct Nodes {
    lo: [f64; 2],
    h: [f64; 2],
    m: usize,
}

impl Nodes {
    /// The node index of a coordinate (NaN-safe: `None` off the node lattice, beyond rounding).
    fn index(&self, x: [f64; 2]) -> Option<usize> {
        let t = [
            (x[0] - self.lo[0]) / self.h[0],
            (x[1] - self.lo[1]) / self.h[1],
        ];
        let r = t.map(f64::round);
        let ok = |d: usize| (t[d] - r[d]).abs() <= 1e-6 && r[d] >= 0.0 && r[d] < self.m as f64;
        (ok(0) && ok(1)).then(|| r[0] as usize * self.m + r[1] as usize)
    }
}

/// A fixed table (`f` or `g`).
#[derive(Clone, Debug)]
struct Table {
    at: Nodes,
    v: Arc<Vec<f64>>,
}

impl Table {
    fn value(&self, x: [f64; 2]) -> f64 {
        self.at.index(x).map_or(f64::NAN, |k| self.v[k])
    }
}

/// `f(x)` from a table.
struct TabRhs(Table);

impl MaRhs<2> for TabRhs {
    fn f(&self, x: [f64; 2], _u: f64, _p: [f64; 2], _t: f64) -> f64 {
        self.0.value(x)
    }
}

/// The right-hand side `q` of the start problem (updated between Poisson solves).
struct QRhs {
    at: Nodes,
    q: Arc<RwLock<Vec<f64>>>,
}

impl MaRhs<2> for QRhs {
    fn f(&self, x: [f64; 2], _u: f64, _p: [f64; 2], _t: f64) -> f64 {
        let q = self.q.read().unwrap_or_else(|e| e.into_inner());
        self.at.index(x).map_or(f64::NAN, |k| q[k])
    }
}

type Bfn = Box<dyn Fn([f64; 2], f64) -> f64 + Send + Sync>;
type Guess = MongeAmpere9<QRhs, FnData<Bfn>>;

fn bc(g: &Table) -> FnData<Bfn> {
    let g = g.clone();
    FnData(Box::new(move |x, _t| g.value(x)))
}

struct Input {
    bx: [f64; 4],
    n: usize,
    atol: f64,
    g: Vec<f64>,
    f: Vec<f64>,
    /// the boundary refinement `K` and the data at the refined boundary points (`gb`)
    gb: Option<(usize, Vec<f64>)>,
}

fn parse(text: &str) -> Result<Input, String> {
    let (mut bx, mut n, mut atol, mut g, mut f, mut gb) = (None, None, None, None, None, None);
    let toks: Vec<&str> = text.split_whitespace().collect();
    let mut k = 0;
    let take = |k: &mut usize, what: &str| -> Result<f64, String> {
        let t = toks
            .get(*k)
            .ok_or(format!("ma-tab input: {what} missing"))?;
        *k += 1;
        t.parse::<f64>()
            .map_err(|e| format!("ma-tab input: {what}: {e}"))
    };
    while k < toks.len() {
        let key = toks[k];
        k += 1;
        match key {
            "box" => {
                let mut b = [0.0; 4];
                for v in &mut b {
                    *v = take(&mut k, "box")?;
                }
                bx = Some(b);
            }
            "intervals" => {
                let v = take(&mut k, "intervals")?;
                if !((4.0..=4096.0).contains(&v)
                    && v.fract() == 0.0
                    && (v as u64).is_multiple_of(2))
                {
                    return Err("ma-tab input: intervals even, in [4, 4096]".into());
                }
                n = Some(v as usize);
            }
            "atol" => atol = Some(take(&mut k, "atol")?),
            "g" | "f" => {
                let nn = n.ok_or("ma-tab input: intervals before g and f")?;
                let mut v = Vec::with_capacity((nn + 1) * (nn + 1));
                for _ in 0..(nn + 1) * (nn + 1) {
                    v.push(take(&mut k, key)?);
                }
                if key == "g" {
                    g = Some(v);
                } else {
                    f = Some(v);
                }
            }
            "gb" => {
                let nn = n.ok_or("ma-tab input: intervals before gb")?;
                let kk = take(&mut k, "gb K")?;
                if !((1.0..=64.0).contains(&kk) && kk.fract() == 0.0) {
                    return Err("ma-tab input: gb K in [1, 64]".into());
                }
                let kk = kk as usize;
                let mut v = Vec::with_capacity(4 * kk * nn);
                for _ in 0..4 * kk * nn {
                    v.push(take(&mut k, "gb")?);
                }
                gb = Some((kk, v));
            }
            _ => return Err(format!("ma-tab input: unknown key {key}")),
        }
    }
    let (Some(bx), Some(n), Some(atol), Some(g), Some(f)) = (bx, n, atol, g, f) else {
        return Err("ma-tab input: box, intervals, atol, g and f are required".into());
    };
    if !(bx.iter().all(|v| v.is_finite()) && bx[1] > bx[0] && bx[3] > bx[2]) {
        return Err("ma-tab input: a finite box with b > a".into());
    }
    if !(atol > 0.0 && atol.is_finite()) {
        return Err("ma-tab input: atol > 0".into());
    }
    Ok(Input {
        bx,
        n,
        atol,
        g,
        f,
        gb,
    })
}

/// What one solve reports.
struct Solved {
    /// this PE's block of `u`
    u: Vec<f64>,
    poisson_solves: u64,
    pcg_iters: u64,
    bfo_change: f64,
    newton_iters: u64,
    inner_iters: u64,
    fnorm0: f64,
    fnorm: f64,
    wall_s: f64,
}

fn max_all<C: Comm + ?Sized>(comm: &mut C, x: f64) -> Result<f64, String> {
    let mut m = [x.to_bits()];
    comm.allreduce_u64(&mut m, ReduceOp::Max).map_err(e2s)?;
    Ok(f64::from_bits(m[0]))
}

type Lin = LinearError<Infallible, Infallible>;

/// **Collective**: the start (Laplace or BFO) on `guess`, then Newton on `p` (same layout).
#[allow(clippy::too_many_arguments)]
fn solve<P, M, C>(
    p: &mut P,
    guess: &mut Guess,
    q: &RwLock<Vec<f64>>,
    f: &Table,
    comm: &mut C,
    bfo: bool,
    atol: f64,
    precond: impl FnMut(&mut P) -> Result<M, Lin>,
) -> Result<Solved, String>
where
    P: NonlinearProblem<f64, Error = Infallible>,
    M: Preconditioner<f64, Error = Infallible>,
    C: Comm + ?Sized,
{
    let t0 = Instant::now();
    let idx: Vec<usize> = guess
        .coords()
        .iter()
        .map(|&x| {
            f.at.index(x)
                .ok_or("ma-tab: a grid point off the node table")
        })
        .collect::<Result<_, _>>()?;
    {
        let mut qw = q.write().unwrap_or_else(|e| e.into_inner());
        for &k in &idx {
            qw[k] = f.v[k];
        }
    }
    let nl = idx.len();
    let gmg = GmgOpts::default();
    let lin = LinearOpts::new(1e-10, 500);
    let mut v = vec![0.0; nl];
    let mut pcg = guess.initial_guess(comm, &mut v, &gmg, &lin).map_err(e2s)?;
    let mut solves = 1u64;
    let mut change = f64::INFINITY;
    if bfo {
        let mut r = vec![0.0; nl];
        let mut w = vec![0.0; nl];
        while solves < 2000 {
            // q <- f + (q - det D²_h u): the residual of the start problem
            let Ok(()) = guess.residual(&v, &mut r);
            {
                let mut qw = q.write().unwrap_or_else(|e| e.into_inner());
                for (&k, rk) in idx.iter().zip(&r) {
                    qw[k] = (f.v[k] + rk).max(0.0);
                }
            }
            pcg += guess.initial_guess(comm, &mut w, &gmg, &lin).map_err(e2s)?;
            solves += 1;
            let local = v
                .iter()
                .zip(&w)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f64, f64::max);
            change = max_all(comm, local)?;
            std::mem::swap(&mut v, &mut w);
            if change < 1e-6 {
                break;
            }
        }
    }
    let newton = NewtonOpts::new(0.0, 60)
        .with_atol(atol)
        .with_inner(LinearOpts::new(1e-4, 600).with_restart(40));
    let o = newton_krylov(p, comm, &mut v, &newton, precond, None, |_, _, _| Ok(()))
        .map_err(|e| format!("Newton: {e}"))?;
    Ok(Solved {
        u: v,
        poisson_solves: solves,
        pcg_iters: pcg,
        bfo_change: change,
        newton_iters: o.result.iters,
        inner_iters: o.stats.counts.inner_iters.iter().sum(),
        fnorm0: o.result.fnorm0,
        fnorm: o.result.fnorm,
        wall_s: t0.elapsed().as_secs_f64(),
    })
}

fn to_lin<E: std::fmt::Display>(e: E) -> Lin {
    let _ = e;
    SolverError::InvalidInput("ma-tab: the preconditioner set-up failed")
}

/// The scheme of a run: 0 = the 9-point scheme, otherwise the wide stencil of that width.
fn scheme(s: &str) -> Result<u8, String> {
    match s {
        "nine" => Ok(0),
        "wide1" => Ok(1),
        "wide2" => Ok(2),
        "wide3" => Ok(3),
        _ => Err(format!(
            "ma-tab: unknown scheme {s} (nine, wide1, wide2, wide3)"
        )),
    }
}

/// The full node array: the boundary from `g`, the interior from `u` (lexicographic over the interior grid).
fn nodes(n: usize, g: &[f64], u: &[f64]) -> Vec<f64> {
    let m = n + 1;
    let mut out = g.to_vec();
    for i in 1..n {
        for j in 1..n {
            out[i * m + j] = u[(i - 1) * (n - 1) + (j - 1)];
        }
    }
    out
}

fn push_vals(s: &mut String, name: &str, v: &[f64]) {
    let _ = writeln!(s, "{name}");
    for c in v.chunks(8) {
        let line: Vec<String> = c.iter().map(|x| format!("{x:?}")).collect();
        let _ = writeln!(s, "{}", line.join(" "));
    }
}

/// The subcommand (module docs).
pub(super) fn run(cx: &mut Ctx, rest: &[String]) -> R {
    let (Some(inp), Some(out)) = (rest.first(), rest.get(1)) else {
        return Err("usage: ma-tab IN OUT [nine|wide1|wide2|wide3] [bfo|laplace]".into());
    };
    let w = scheme(rest.get(2).map_or("nine", String::as_str))?;
    let bfo = match rest.get(3).map_or("bfo", String::as_str) {
        "bfo" => true,
        "laplace" => false,
        s => return Err(format!("ma-tab: unknown start {s} (bfo, laplace)")),
    };
    let local = std::fs::read_to_string(inp)
        .map_err(|e| format!("ma-tab: read {inp}: {e}"))
        .and_then(|t| parse(&t));
    cx.agree(local.as_ref().map(|_| ()).map_err(Clone::clone))?;
    let Ok(input) = local else {
        return Err("unreachable".into());
    };
    let n = input.n;
    let b = input.bx;
    let at = Nodes {
        lo: [b[0], b[2]],
        h: [(b[1] - b[0]) / n as f64, (b[3] - b[2]) / n as f64],
        m: n + 1,
    };
    let ft = Table {
        at: at.clone(),
        v: Arc::new(input.f.clone()),
    };
    // the Dirichlet data: the boundary nodes of g, or the refined boundary of gb
    let gt = match &input.gb {
        None => Table {
            at: at.clone(),
            v: Arc::new(input.g.clone()),
        },
        Some((kk, v)) => {
            let m = kk * n + 1;
            let mut t = vec![f64::NAN; m * m];
            let mut it = v.iter();
            let mut put = |i: usize, j: usize| {
                if let Some(x) = it.next() {
                    t[i * m + j] = *x;
                }
            };
            for i in [0, m - 1] {
                for j in 0..m {
                    put(i, j);
                }
            }
            for j in [0, m - 1] {
                for i in 1..m - 1 {
                    put(i, j);
                }
            }
            Table {
                at: Nodes {
                    lo: at.lo,
                    h: [at.h[0] / *kk as f64, at.h[1] / *kk as f64],
                    m,
                },
                v: Arc::new(t),
            }
        }
    };
    let grid = Grid::<2>::new(
        [(n - 1) as u64; 2],
        [b[0], b[2]],
        [b[1], b[3]],
        [Boundary::Dirichlet; 2],
    )
    .map_err(e2s)?;
    let dec = BoxDecomp::balanced(&grid, cx.np, (w as usize).max(1)).map_err(e2s)?;
    let lay = GridLayout::new(&grid, &dec, cx.me).map_err(e2s)?;
    let name = format!(
        "N{n}-{}",
        if w == 0 {
            "nine".to_string()
        } else {
            format!("wide{w}")
        }
    );
    let q = Arc::new(RwLock::new(vec![0.0; (n + 1) * (n + 1)]));
    let mut guess = MongeAmpere9::new(
        &cx.team,
        grid.clone(),
        dec.clone(),
        QRhs {
            at: at.clone(),
            q: q.clone(),
        },
        bc(&gt),
        GridHaloOpts::default(),
    )
    .map_err(e2s)?;
    let o = GridHaloOpts::default();
    let gmg_pc = |p: &mut MongeAmpere9<TabRhs, FnData<Bfn>>| {
        p.gmg(&GmgOpts::default(), MgOpts::default())
            .map_err(to_lin)
    };
    let ilu_pc = |p: &mut MongeAmpereWide<TabRhs, FnData<Bfn>>| {
        let blk = p.jacobian_block();
        BlockIlu0::new(&*p, &blk).map_err(to_lin)
    };
    let dist = if w == 0 {
        let mut p = MongeAmpere9::new(
            &cx.team,
            grid.clone(),
            dec.clone(),
            TabRhs(ft.clone()),
            bc(&gt),
            o,
        )
        .map_err(e2s)?;
        solve(
            &mut p,
            &mut guess,
            &q,
            &ft,
            &mut cx.comm,
            bfo,
            input.atol,
            gmg_pc,
        )?
    } else {
        let mut p = MongeAmpereWide::new(
            &cx.team,
            grid.clone(),
            dec.clone(),
            w,
            TabRhs(ft.clone()),
            bc(&gt),
            o,
        )
        .map_err(e2s)?;
        solve(
            &mut p,
            &mut guess,
            &q,
            &ft,
            &mut cx.comm,
            bfo,
            input.atol,
            ilu_pc,
        )?
    };
    drop(guess);
    let gu = gather_grid(&mut cx.comm, &lay, &dist.u).map_err(e2s)?;
    if let Some(u) = &gu {
        cx.digest(
            &format!("ma-tab-{name}-{}", if bfo { "bfo" } else { "laplace" }),
            digest(u),
        );
    }
    let (np, pes) = (cx.np, dec.pes);
    on_root(cx, || {
        let Some(ud) = &gu else {
            return Err("gather".into());
        };
        let qs = Arc::new(RwLock::new(vec![0.0; (n + 1) * (n + 1)]));
        let mut sg = MongeAmpere9::serial(
            grid.clone(),
            QRhs {
                at: at.clone(),
                q: qs.clone(),
            },
            bc(&gt),
        )
        .map_err(e2s)?;
        let mut sc = SerialComm;
        let (ser, res) = if w == 0 {
            let mut p =
                MongeAmpere9::serial(grid.clone(), TabRhs(ft.clone()), bc(&gt)).map_err(e2s)?;
            let s = solve(&mut p, &mut sg, &qs, &ft, &mut sc, bfo, input.atol, gmg_pc)?;
            let mut r = vec![0.0; s.u.len()];
            let Ok(()) = p.residual(&s.u, &mut r);
            (s, r)
        } else {
            let mut p = MongeAmpereWide::serial(grid.clone(), w, TabRhs(ft.clone()), bc(&gt))
                .map_err(e2s)?;
            let s = solve(&mut p, &mut sg, &qs, &ft, &mut sc, bfo, input.atol, ilu_pc)?;
            let mut r = vec![0.0; s.u.len()];
            let Ok(()) = p.residual(&s.u, &mut r);
            (s, r)
        };
        let rd = rel_diff(&mut sc, ud, &ser.u).map_err(e2s)?;
        let ad = ud
            .iter()
            .zip(&ser.u)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f64, f64::max);
        let rmax = res.iter().fold(0.0f64, |m, x| m.max(x.abs()));
        let mut s = String::new();
        let _ = writeln!(
            s,
            "meta scheme {} start {} intervals {n} np {np} pes {}x{} atol {:e}",
            if w == 0 {
                "nine".to_string()
            } else {
                format!("wide{w}")
            },
            if bfo { "bfo" } else { "laplace" },
            pes[0],
            pes[1],
            input.atol
        );
        for (tag, r) in [("serial", &ser), ("dist", &dist)] {
            let _ = writeln!(
                s,
                "meta {tag} poisson_solves {} pcg_iters {} bfo_change {:e} newton_iters {} inner_iters {} fnorm0 {:e} fnorm {:e} wall_s {:.4}",
                r.poisson_solves,
                r.pcg_iters,
                r.bfo_change,
                r.newton_iters,
                r.inner_iters,
                r.fnorm0,
                r.fnorm,
                r.wall_s
            );
        }
        let _ = writeln!(
            s,
            "meta compare dist_vs_serial_rel {rd:e} dist_vs_serial_abs {ad:e} bitwise {} res_serial_max {rmax:e}",
            digest(ud) == digest(&ser.u)
        );
        push_vals(&mut s, "u_serial", &nodes(n, &input.g, &ser.u));
        push_vals(&mut s, "u_dist", &nodes(n, &input.g, ud));
        push_vals(&mut s, "res_serial", &res);
        std::fs::write(out, s).map_err(|e| format!("ma-tab: write {out}: {e}"))?;
        println!(
            "  ma-tab {name} pes {pes:?}: poisson {} newton {} (serial {}) |F|_2 {:.2e} max|F| {rmax:.2e}, dist vs serial rel {rd:.3e} abs {ad:.3e}, wall {:.2}s",
            dist.poisson_solves, dist.newton_iters, ser.newton_iters, dist.fnorm, dist.wall_s
        );
        Ok(())
    })
}
