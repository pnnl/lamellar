//! `pde-dist ma-tab IN OUT [nine | wide1 | wide2 | wide3] [bfo | laplace]`: a tabulated Eguchi-Hanson oracle case
//! ([`EhTable`]: `det D²u = f(x)` on a box, `f` and the Dirichlet data as node tables; no case constants live here).
//! A thin wrapper of the library: the table, the start ([`MongeAmpere9::initial_guess_with`], [`GuessStart::BFO`] by
//! default, else [`GuessStart::Laplace`]), Newton-Krylov to `|F|_2 <= atol` (GMRES with the rediscretized GMG cycle
//! for the 9-point scheme, with `BlockIlu0` for the wide stencil, whose start is the 9-point one), and the discrete
//! convexity of the result ([`report_convexity`], required by the table).
//!
//! It solves on the balanced decomposition of the PEs and, on PE 0, serially. **Output** (`OUT`, written by PE 0):
//! `meta` lines, then `u_serial`, `u_dist` (the `(N + 1)²` node values, boundary included) and `res_serial` (the
//! residual `f - det D²_h u` at the `(N - 1)²` interior nodes), each followed by its values. A `DIGEST` line hashes the
//! distributed solution, and a `REPORT` line has the case report of the distributed run. The subcommand fails if
//! either solution is not convex.

use super::{Ctx, R, digest, e2s, on_root};
use lamellar_pde::bc::FnData;
use lamellar_pde::cases::monge_ampere::{Bdata, EhTable, TabRhs, report_convexity};
use lamellar_pde::disc::monge_ampere::{
    Convexity, GuessStart, GuessStats, MongeAmpere9, MongeAmpereWide,
};
use lamellar_pde::grid::{BoxDecomp, GridLayout, gather_grid};
use lamellar_pde::halo::GridHaloOpts;
use lamellar_pde::mg::GmgOpts;
use lamellar_pde::report::{CaseReport, rel_diff};
use lamellar_solvers::SolverError;
use lamellar_solvers::comm::{Comm, SerialComm};
use lamellar_solvers::linear::mg::{MgOpts, Multigrid};
use lamellar_solvers::linear::{BlockIlu0, LinearError, LinearOpts, Preconditioner};
use lamellar_solvers::nonlinear::{NewtonOpts, NonlinearProblem, newton_krylov};
use std::convert::Infallible;
use std::fmt::Write as _;
use std::time::Instant;

type Nine = MongeAmpere9<TabRhs, FnData<Bdata>>;
type Wide = MongeAmpereWide<TabRhs, FnData<Bdata>>;
type Lin = LinearError<Infallible, Infallible>;

/// What one solve reports.
struct Solved {
    /// this PE's block of `u`
    u: Vec<f64>,
    guess: GuessStats,
    newton_iters: u64,
    inner_iters: u64,
    fnorm0: f64,
    fnorm: f64,
    conv: Convexity,
    wall_s: f64,
}

/// Newton's result: `(u, iterations, inner iterations, |F_0|, |F|)`.
type NewtonOut = (Vec<f64>, u64, u64, f64, f64);

fn to_lin<E: std::fmt::Display>(e: E) -> Lin {
    let _ = e;
    SolverError::InvalidInput("ma-tab: the preconditioner set-up failed")
}

/// **Collective**: Newton on `p` from `v` (the start).
fn newton<P, M, C>(
    p: &mut P,
    comm: &mut C,
    mut v: Vec<f64>,
    atol: f64,
    precond: impl FnMut(&mut P) -> Result<M, Lin>,
) -> Result<NewtonOut, String>
where
    P: NonlinearProblem<f64, Error = Infallible>,
    M: Preconditioner<f64, Error = Infallible>,
    C: Comm + ?Sized,
{
    let opts = NewtonOpts::new(0.0, 60)
        .with_atol(atol)
        .with_inner(LinearOpts::new(1e-4, 600).with_restart(40));
    let o = newton_krylov(p, comm, &mut v, &opts, precond, None, |_, _, _| Ok(()))
        .map_err(|e| format!("Newton: {e}"))?;
    Ok((
        v,
        o.result.iters,
        o.stats.counts.inner_iters.iter().sum(),
        o.result.fnorm0,
        o.result.fnorm,
    ))
}

fn gmg_pc(p: &mut Nine) -> Result<Multigrid<f64, Infallible>, Lin> {
    p.gmg(&GmgOpts::default(), MgOpts::default())
        .map_err(to_lin)
}

fn ilu_pc(p: &mut Wide) -> Result<BlockIlu0<f64>, Lin> {
    let blk = p.jacobian_block();
    BlockIlu0::new(&*p, &blk).map_err(to_lin)
}

/// **Collective**: the run on `nine` (the 9-point problem, also the start's) and, for the wide stencil, `wide`.
fn solve<C: Comm + ?Sized>(
    nine: &mut Nine,
    wide: Option<&mut Wide>,
    comm: &mut C,
    start: GuessStart,
    atol: f64,
) -> Result<Solved, String> {
    let t0 = Instant::now();
    let mut v = vec![0.0; nine.coords().len()];
    let guess = nine
        .initial_guess_with(
            comm,
            &mut v,
            &GmgOpts::default(),
            &LinearOpts::new(1e-10, 500),
            start,
        )
        .map_err(e2s)?;
    let ((u, newton_iters, inner_iters, fnorm0, fnorm), conv) = match wide {
        None => {
            let r = newton(nine, comm, v, atol, gmg_pc)?;
            let c = nine.convexity(comm, &r.0).map_err(e2s)?;
            (r, c)
        }
        Some(w) => {
            let r = newton(w, comm, v, atol, ilu_pc)?;
            let c = w.convexity(comm, &r.0).map_err(e2s)?;
            (r, c)
        }
    };
    Ok(Solved {
        u,
        guess,
        newton_iters,
        inner_iters,
        fnorm0,
        fnorm,
        conv,
        wall_s: t0.elapsed().as_secs_f64(),
    })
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

fn push_vals(s: &mut String, name: &str, v: &[f64]) {
    let _ = writeln!(s, "{name}");
    for c in v.chunks(8) {
        let line: Vec<String> = c.iter().map(|x| format!("{x:?}")).collect();
        let _ = writeln!(s, "{}", line.join(" "));
    }
}

/// The case report of a run.
fn report(s: &Solved, required: bool) -> CaseReport {
    let mut r = CaseReport::new("monge_ampere_table");
    r.value("poisson_solves", s.guess.solves as f64)
        .value("pcg_iters", s.guess.pcg_iters as f64)
        .value("newton_iters", s.newton_iters as f64)
        .value("inner_iters", s.inner_iters as f64)
        .value("fnorm", s.fnorm);
    report_convexity(&mut r, &s.conv, required);
    r
}

/// The subcommand (module docs).
pub(super) fn run(cx: &mut Ctx, rest: &[String]) -> R {
    let (Some(inp), Some(out)) = (rest.first(), rest.get(1)) else {
        return Err("usage: ma-tab IN OUT [nine|wide1|wide2|wide3] [bfo|laplace]".into());
    };
    let w = scheme(rest.get(2).map_or("nine", String::as_str))?;
    let (start, sname) = match rest.get(3).map_or("bfo", String::as_str) {
        "bfo" => (GuessStart::BFO, "bfo"),
        "laplace" => (GuessStart::Laplace, "laplace"),
        s => return Err(format!("ma-tab: unknown start {s} (bfo, laplace)")),
    };
    let local =
        EhTable::from_file(std::path::Path::new(inp)).map_err(|e| format!("ma-tab: {inp}: {e}"));
    cx.agree(local.as_ref().map(|_| ()).map_err(Clone::clone))?;
    let Ok(table) = local else {
        return Err("unreachable".into());
    };
    let n = table.intervals as usize;
    let grid = table.grid().map_err(e2s)?;
    let dec = BoxDecomp::balanced(&grid, cx.np, (w as usize).max(1)).map_err(e2s)?;
    let lay = GridLayout::new(&grid, &dec, cx.me).map_err(e2s)?;
    let sch = if w == 0 {
        "nine".to_string()
    } else {
        format!("wide{w}")
    };
    let name = format!("N{n}-{sch}");
    let o = GridHaloOpts::default();
    let mut nine = MongeAmpere9::new(
        &cx.team,
        grid.clone(),
        dec.clone(),
        table.rhs(),
        table.boundary(),
        o.clone(),
    )
    .map_err(e2s)?;
    let mut wide = if w == 0 {
        None
    } else {
        Some(
            MongeAmpereWide::new(
                &cx.team,
                grid.clone(),
                dec.clone(),
                w,
                table.rhs(),
                table.boundary(),
                o,
            )
            .map_err(e2s)?,
        )
    };
    let dist = solve(&mut nine, wide.as_mut(), &mut cx.comm, start, table.atol)?;
    drop((nine, wide));
    let gu = gather_grid(&mut cx.comm, &lay, &dist.u).map_err(e2s)?;
    if let Some(u) = &gu {
        cx.digest(&format!("ma-tab-{name}-{sname}"), digest(u));
    }
    let required = table.convexity_required();
    let rep = report(&dist, required);
    let (np, pes) = (cx.np, dec.pes);
    on_root(cx, || {
        let Some(ud) = &gu else {
            return Err("gather".into());
        };
        let mut sc = SerialComm;
        let mut sn =
            MongeAmpere9::serial(grid.clone(), table.rhs(), table.boundary()).map_err(e2s)?;
        let mut sw = if w == 0 {
            None
        } else {
            Some(
                MongeAmpereWide::serial(grid.clone(), w, table.rhs(), table.boundary())
                    .map_err(e2s)?,
            )
        };
        let ser = solve(&mut sn, sw.as_mut(), &mut sc, start, table.atol)?;
        let mut res = vec![0.0; ser.u.len()];
        match sw.as_mut() {
            None => {
                let Ok(()) = sn.residual(&ser.u, &mut res);
            }
            Some(p) => {
                let Ok(()) = p.residual(&ser.u, &mut res);
            }
        }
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
            "meta scheme {sch} start {sname} intervals {n} np {np} pes {}x{} atol {:e}",
            pes[0], pes[1], table.atol
        );
        for (tag, r) in [("serial", &ser), ("dist", &dist)] {
            let _ = writeln!(
                s,
                "meta {tag} poisson_solves {} pcg_iters {} bfo_change {:e} newton_iters {} inner_iters {} fnorm0 {:e} fnorm {:e} nonconvex {} min_hess_eig {:e} wall_s {:.4}",
                r.guess.solves,
                r.guess.pcg_iters,
                r.guess.last_change,
                r.newton_iters,
                r.inner_iters,
                r.fnorm0,
                r.fnorm,
                r.conv.nonconvex,
                r.conv.min_eig,
                r.wall_s
            );
        }
        let _ = writeln!(
            s,
            "meta compare dist_vs_serial_rel {rd:e} dist_vs_serial_abs {ad:e} bitwise {} res_serial_max {rmax:e}",
            digest(ud) == digest(&ser.u)
        );
        push_vals(&mut s, "u_serial", &table.nodes(&ser.u));
        push_vals(&mut s, "u_dist", &table.nodes(ud));
        push_vals(&mut s, "res_serial", &res);
        std::fs::write(out, s).map_err(|e| format!("ma-tab: write {out}: {e}"))?;
        println!(
            "  ma-tab {name} pes {pes:?}: poisson {} newton {} (serial {}) |F|_2 {:.2e} max|F| {rmax:.2e}, nonconvex {} min eig {:.3e}, dist vs serial rel {rd:.3e} abs {ad:.3e}, wall {:.2}s",
            dist.guess.solves,
            dist.newton_iters,
            ser.newton_iters,
            dist.fnorm,
            dist.conv.nonconvex,
            dist.conv.min_eig,
            dist.wall_s
        );
        println!("REPORT {}", rep.to_json());
        if !(rep.passed() && report(&ser, required).passed()) {
            return Err(format!(
                "ma-tab {name}: a required check failed (non-convex nodes: dist {}, serial {})",
                dist.conv.nonconvex, ser.conv.nonconvex
            ));
        }
        Ok(())
    })
}
