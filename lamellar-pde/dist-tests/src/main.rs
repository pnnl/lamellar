//! The distributed harness of lamellar-pde. Every PE runs the same subcommands; each ends with an agreed PASS / FAIL
//! line on PE 0, and `DIGEST` lines (bit-pattern hashes of results) that a driver script compares across backends.
//!
//! ```text
//! pde-dist [all DIR | stencil | solvers | tdse | ckpt DIR | agree | wave | halo-fail | mg | mg-agg | ma | painleve1 [RESULTS.json] | restart DIR write|resume] -- <launcher options, e.g. --pes 4 --lamellae shmem>
//! pde-dist ma-tab IN OUT [nine|wide1|wide2|wide3] [bfo|laplace] -- <launcher options>
//! pde-dist ma-scale N [RTOL|-] [nine|wide1|wide2] -- <launcher options>
//! ```
//!
//! `ma-tab` (not part of `all`) solves a Monge-Ampère case from tabulated node data ([`ma_tab`]).

// `ensure!(x <= bound)` negates the comparison on purpose: a NaN must fail the check. The expansion of
// `#[lamellar::main]` (runtime code) trips `manual_div_ceil`.
#![allow(clippy::neg_cmp_op_on_partial_ord, clippy::manual_div_ceil)]

use lamellar::{LamellarTeam, LamellarWorld};
use lamellar_pde::bc::Homogeneous;
use lamellar_pde::cases::tdse_harmonic::{Spec, fill_exact, spatial_bound};
use lamellar_pde::disc::Schrodinger;
use lamellar_pde::grid::{
    Boundary, BoxDecomp, Grid, GridLayout, factorizations, field, gather_grid,
};
use lamellar_pde::halo::{GridHalo, GridHaloOpts, HaloSync};
use lamellar_pde::report::rel_diff;
use lamellar_pde::stencil::{FdOrder, Laplacian, Reach, Stencil, StencilOperator, Taps};
use lamellar_pde::{Scalar, c64};
use lamellar_solvers::checkpoint::{
    BlockResume, CheckpointConfig, Checkpointer, CkptError, Resume,
};
use lamellar_solvers::comm::{Comm, SerialComm, TeamComm, any_failed};
use lamellar_solvers::krylov::{self, Evolver, KrylovOpts};
use lamellar_solvers::layout::DistOperator;
use lamellar_solvers::linear::{
    Identity, Jacobi, LinearOperator, LinearOpts, LinearSolver, Method, Shifted, check_apply_block,
};
use lamellar_solvers::time::{TimeOpts, compare};
use lamellar_solvers::{SolverError, seed};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

mod ma_tab;

type R = Result<(), String>;

macro_rules! ensure {
    ($c:expr, $($fmt:tt)*) => {
        if !$c {
            return Err(format!($($fmt)*));
        }
    };
}

fn e2s<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

struct Ctx {
    team: Arc<LamellarTeam>,
    comm: TeamComm,
    me: usize,
    np: usize,
}

impl Ctx {
    fn digest(&self, name: &str, d: u64) {
        if self.me == 0 {
            println!("DIGEST np={} {name} {d:016x}", self.np);
        }
    }
    /// Agree on a local check: Err on every PE if it failed on any.
    fn agree(&mut self, local: R) -> R {
        let any = any_failed(&mut self.comm, local.is_err()).map_err(e2s)?;
        match local {
            Err(e) => Err(e),
            Ok(()) if any => Err("failed on another PE".into()),
            Ok(()) => Ok(()),
        }
    }
}

/// A digest of the bit patterns of a vector.
fn digest<S: Scalar>(x: &[S]) -> u64 {
    let mut h = 0x5151_5151u64;
    let mut w = [0.0f64; 2];
    for v in x {
        v.to_words(&mut w);
        for t in w.iter().take(S::WORDS) {
            h = seed::mix(h ^ t.to_bits());
        }
    }
    h
}

fn seeded<const D: usize>(lay: &GridLayout<D>, s: u64) -> Vec<c64> {
    let mut x = vec![c64::new(0.0, 0.0); lay.local_len()];
    field::fill_indexed(lay, &mut x, |k, _| {
        c64::new(seed::normal(s, 0, k), seed::normal(s, 1, k))
    })
    .unwrap_or_default();
    x
}

// ------------------------------------------------------------------------------------------------ stencil

/// Every decomposition of np into D factors that fits the stencil (box extents >= width where split or periodic).
fn decomps<const D: usize>(g: &Grid<D>, np: usize, w: usize) -> Vec<BoxDecomp<D>> {
    factorizations::<D>(np)
        .into_iter()
        .filter(|f| {
            (0..D).all(|d| {
                let min = g.n[d] / f[d] as u64;
                min >= 1
                    && (!(f[d] > 1 || g.bc[d] == Boundary::Periodic) || min >= w as u64)
                    && g.n[d] >= w as u64
            })
        })
        .map(BoxDecomp::new)
        .collect()
}

/// Distributed apply (gathered) equals the serial apply bitwise, for every decomposition of this PE count, and
/// apply_block(2) equals the column loop.
fn stencil_case<St: Stencil<c64, D> + Clone, const D: usize>(
    cx: &mut Ctx,
    g: &Grid<D>,
    st: &St,
    sync: HaloSync,
    tag: &str,
) -> Result<usize, String> {
    let mut tested = 0;
    for dec in decomps(g, cx.np, st.width()) {
        let opts = GridHaloOpts::default()
            .with_sync(sync)
            .with_stress(sync == HaloSync::NeighbourFlag);
        let mut op = StencilOperator::new(
            &cx.team,
            g.clone(),
            dec.clone(),
            st.clone(),
            Homogeneous,
            opts,
        )
        .map_err(|e| format!("{tag} {:?}: {e}", dec.pes))?;
        let lay = op.layout().clone();
        let x = seeded(&lay, 17);
        // a y one element short on every PE: the exchange still synchronizes, nothing is written, and the
        // applies below (on the next halo slots) are still bitwise equal to serial
        let mut short = vec![c64::new(7.0, 0.0); x.len().saturating_sub(1)];
        op.apply(&x, &mut short).map_err(e2s)?;
        ensure!(
            short.iter().all(|v| v.bits_eq(c64::new(7.0, 0.0))),
            "{tag} pes {:?}: an apply into a short y wrote it",
            dec.pes
        );
        let mut y = vec![c64::new(0.0, 0.0); x.len()];
        // twice: both halo slots
        for _ in 0..3 {
            op.apply(&x, &mut y).map_err(e2s)?;
        }
        let gy = gather_grid(&mut cx.comm, &lay, &y).map_err(e2s)?;
        let local = (|| -> R {
            let Some(gy) = gy else { return Ok(()) };
            let mut sop =
                StencilOperator::serial(g.clone(), st.clone(), Homogeneous).map_err(e2s)?;
            let slay = GridLayout::serial(g).map_err(e2s)?;
            let sx = seeded(&slay, 17);
            let mut sy = vec![c64::new(0.0, 0.0); sx.len()];
            sop.apply(&sx, &mut sy).map_err(e2s)?;
            let bad = gy.iter().zip(&sy).filter(|(a, b)| !a.bits_eq(**b)).count();
            ensure!(
                bad == 0,
                "{tag} pes {:?} {sync:?}: {bad} points differ from serial",
                dec.pes
            );
            Ok(())
        })();
        cx.agree(local)?;
        // row-major local_len x 2 (x[i * 2 + j]): x and its conjugate
        let x2: Vec<c64> = x.iter().flat_map(|v| [*v, v.conj()]).collect();
        let same = check_apply_block(&mut op, &mut cx.comm, 2, &x2).map_err(e2s)?;
        ensure!(
            same,
            "{tag} pes {:?}: apply_block(2) differs from the column loop",
            dec.pes
        );
        tested += 1;
    }
    Ok(tested)
}

fn taps<const D: usize>(w: i8, corners: bool) -> Taps<c64, D> {
    let mut t = Vec::new();
    let mut k = 0u64;
    let all: Vec<[i8; D]> = {
        let mut v = vec![[0i8; D]];
        for d in 0..D {
            let mut nv = Vec::new();
            for o in &v {
                for s in -w..=w {
                    let mut p = *o;
                    p[d] = s;
                    nv.push(p);
                }
            }
            v = nv;
        }
        v
    };
    for o in all {
        let nz = o.iter().filter(|&&v| v != 0).count();
        if nz > 1 && !corners {
            continue;
        }
        k += 1;
        t.push((
            o,
            c64::new(seed::uniform(3, 0, k) - 0.5, seed::uniform(3, 1, k) - 0.5),
        ));
    }
    Taps::new(t).with_reach(if corners { Reach::All } else { Reach::Faces })
}

fn stencil_all<const D: usize>(cx: &mut Ctx, n: [u64; D]) -> Result<usize, String> {
    let mut count = 0;
    let bcs: [[Boundary; D]; 3] = [
        [Boundary::Periodic; D],
        [Boundary::Dirichlet; D],
        std::array::from_fn(|d| {
            if d == 0 {
                Boundary::Dirichlet
            } else {
                Boundary::Periodic
            }
        }),
    ];
    for bc in bcs {
        let g = Grid::new(n, [0.0; D], [1.0; D], bc).map_err(e2s)?;
        let lab = format!("D={D} bc={:?}", bc[0]);
        count += stencil_case(
            cx,
            &g,
            &Laplacian::fd2(&g),
            HaloSync::TeamBarrier,
            &format!("{lab} fd2"),
        )?;
        count += stencil_case(
            cx,
            &g,
            &Laplacian::fd4(&g),
            HaloSync::TeamBarrier,
            &format!("{lab} fd4"),
        )?;
        for w in 1..=3i8 {
            count += stencil_case(
                cx,
                &g,
                &taps::<D>(w, true),
                HaloSync::TeamBarrier,
                &format!("{lab} taps{w}-all"),
            )?;
        }
        count += stencil_case(
            cx,
            &g,
            &taps::<D>(3, false),
            HaloSync::TeamBarrier,
            &format!("{lab} taps3-faces"),
        )?;
        // the neighbour-flag synchronization (an option), with the stress delays
        count += stencil_case(
            cx,
            &g,
            &taps::<D>(2, true),
            HaloSync::NeighbourFlag,
            &format!("{lab} taps2-flag"),
        )?;
    }
    Ok(count)
}

fn stencil(cx: &mut Ctx) -> R {
    let t0 = Instant::now();
    // grids large enough that the 1-8 PE decompositions fit a width-3 stencil; at more PEs, grids that still give
    // several decompositions (those that do not fit a stencil are skipped, not failed)
    let big = cx.np > 8;
    let a = stencil_all::<1>(cx, [if big { 3 * cx.np as u64 + 1 } else { 24 }])?;
    let b = stencil_all::<2>(cx, if big { [40, 36] } else { [12, 10] })?;
    let c = stencil_all::<3>(cx, if big { [16, 14, 12] } else { [8, 7, 6] })?;
    if cx.me == 0 {
        println!(
            "  stencil: {} (D=1) + {} (D=2) + {} (D=3) operator/decomposition cases bitwise equal to serial ({:.1}s)",
            a,
            b,
            c,
            t0.elapsed().as_secs_f64()
        );
    }
    ensure!(a + b + c > 0, "no decomposition tested");
    Ok(())
}

// ------------------------------------------------------------------------------------------------ solvers

fn solvers(cx: &mut Ctx) -> R {
    // Poisson: -Δ_h u = f, homogeneous Dirichlet 3D, CG + Jacobi; f = (-Δ_h) u* for a seeded u*
    let g =
        Grid::<3>::new([12, 10, 9], [0.0; 3], [1.0; 3], [Boundary::Dirichlet; 3]).map_err(e2s)?;
    let dec = BoxDecomp::balanced(&g, cx.np, 1).map_err(e2s)?;
    let lap = StencilOperator::<f64, _, _, 3>::new(
        &cx.team,
        g.clone(),
        dec,
        Laplacian::fd2(&g),
        Homogeneous,
        GridHaloOpts::default(),
    )
    .map_err(e2s)?;
    let lay = lap.layout().clone();
    let mut a = Shifted::new(lap, -1.0, 0.0);
    let mut us = vec![0.0f64; lay.local_len()];
    field::fill_indexed(&lay, &mut us, |k, _| seed::uniform(9, 0, k) - 0.5).map_err(e2s)?;
    let mut f = vec![0.0; us.len()];
    a.apply(&us, &mut f).map_err(e2s)?;
    // kappa(-Δ_h) <= (4 sum 1/h^2) / (pi^2 sum 1/L^2) with L = 1 (the discrete smallest eigenvalue is within a few
    // percent of the continuous one at these sizes; factor 1.2 for that)
    let lmax: f64 = (0..3).map(|d| 4.0 / (g.h(d) * g.h(d))).sum();
    let lmin = 3.0 * std::f64::consts::PI.powi(2) / 1.2;
    let kappa = lmax / lmin;
    let rtol = 1e-10;
    let mut m = Jacobi::new(&a).map_err(e2s)?;
    let mut x = vec![0.0; us.len()];
    let o = lamellar_solvers::linear::cg(
        &mut a,
        &mut m,
        &mut cx.comm,
        &f,
        &mut x,
        &LinearOpts::new(rtol, 1000),
    )
    .map_err(e2s)?;
    let err = rel_diff(&mut cx.comm, &x, &us).map_err(e2s)?;
    if cx.me == 0 {
        println!(
            "  poisson CG+Jacobi: {} iterations, |x - u*|/|u*| = {err:.3e} (bound kappa rtol = {:.3e})",
            o.result.iters,
            kappa * rtol
        );
    }
    ensure!(
        err <= kappa * rtol,
        "poisson error {err:e} > kappa*rtol {:e}",
        kappa * rtol
    );
    let gx = gather_grid(&mut cx.comm, &lay, &x).map_err(e2s)?;
    if let Some(gx) = &gx {
        cx.digest("poisson-cg", digest(gx));
    }
    // GMRES on the same system
    let mut x2 = vec![0.0; us.len()];
    let mut id = Identity::new(&a);
    let _ = lamellar_solvers::linear::gmres(
        &mut a,
        &mut id,
        &mut cx.comm,
        &f,
        &mut x2,
        &LinearOpts::new(rtol, 2000).with_restart(30),
    )
    .map_err(e2s)?;
    let err2 = rel_diff(&mut cx.comm, &x2, &us).map_err(e2s)?;
    ensure!(err2 <= kappa * rtol, "poisson GMRES error {err2:e}");
    // COCG and GMRES on the CN system I + i tau H (2D Schrödinger, periodic), against the serial solve: both are
    // within kappa * rtol of the exact solution, kappa(I + i tau H) <= sqrt(1 + (tau ||H||)^2)
    let sp = Spec::<2>::new(32, 12.0, 1.0, [1.0, 0.5], FdOrder::Fd2);
    let g2 = sp.grid().map_err(e2s)?;
    let dec2 = BoxDecomp::balanced(&g2, cx.np, 1).map_err(e2s)?;
    let h = Schrodinger::new(
        &cx.team,
        g2.clone(),
        dec2,
        FdOrder::Fd2,
        sp.potential(),
        GridHaloOpts::default(),
    )
    .map_err(e2s)?;
    let lay2 = h.layout().clone();
    let tau = 0.05;
    let mut sys = Shifted::new(h, c64::new(0.0, tau), c64::new(1.0, 0.0));
    let b = seeded(&lay2, 23);
    let hn: f64 = (0..2).map(|d| 2.0 / (g2.h(d) * g2.h(d))).sum::<f64>() + 0.5 * 2.0 * 36.0;
    let kap = (1.0 + (tau * hn).powi(2)).sqrt();
    let gb = gather_grid(&mut cx.comm, &lay2, &b).map_err(e2s)?;
    for method in [Method::Cocg, Method::Gmres] {
        let mut x = vec![c64::new(0.0, 0.0); b.len()];
        let mut m = Jacobi::new(&sys).map_err(e2s)?;
        let mut s = LinearSolver::new(method, LinearOpts::new(1e-12, 500)).map_err(e2s)?;
        let _ = s
            .solve(&mut sys, &mut m, &mut cx.comm, &b, &mut x)
            .map_err(e2s)?;
        let gx = gather_grid(&mut cx.comm, &lay2, &x).map_err(e2s)?;
        let local = (|| -> R {
            let (Some(gx), Some(gb)) = (&gx, &gb) else {
                return Ok(());
            };
            let hs = Schrodinger::serial(g2.clone(), FdOrder::Fd2, sp.potential()).map_err(e2s)?;
            let mut ss = Shifted::new(hs, c64::new(0.0, tau), c64::new(1.0, 0.0));
            let mut xs = vec![c64::new(0.0, 0.0); gb.len()];
            let mut ms = Jacobi::new(&ss).map_err(e2s)?;
            let _ = LinearSolver::new(method, LinearOpts::new(1e-12, 500))
                .map_err(e2s)?
                .solve(&mut ss, &mut ms, &mut SerialComm, gb, &mut xs)
                .map_err(e2s)?;
            let d = rel_diff(&mut SerialComm, gx, &xs).map_err(e2s)?;
            let bound = 2.0 * kap * 1e-12;
            println!(
                "  {method:?} on I + i tau H: |x_P - x_serial|/|x| = {d:.3e} (bound 2 kappa rtol = {bound:.3e})"
            );
            ensure!(d <= bound, "{method:?}: {d:e} > {bound:e}");
            Ok(())
        })();
        cx.agree(local)?;
    }
    // an argument error on one PE is agreed: Shape on that PE, Remote on the others
    if cx.np > 1 {
        let bad = if cx.me == 1 {
            f[..f.len() - 1].to_vec()
        } else {
            f.clone()
        };
        let mut x = vec![0.0; us.len()];
        let mut m = Jacobi::new(&a).map_err(e2s)?;
        let r = lamellar_solvers::linear::cg(
            &mut a,
            &mut m,
            &mut cx.comm,
            &bad,
            &mut x,
            &LinearOpts::new(rtol, 10),
        );
        let ok = matches!(
            (&r, cx.me == 1),
            (Err(SolverError::Shape { what: "b", .. }), true) | (Err(SolverError::Remote), false)
        );
        ensure!(
            ok,
            "PE {}: expected an agreed Shape/Remote, got {r:?}",
            cx.me
        );
    }
    Ok(())
}

// ------------------------------------------------------------------------------------------------ tdse

fn tdse_spec() -> Spec<3> {
    // omega (L - 2 max|a|)^2 = 100 >= 75; a quarter period, two outputs
    Spec::<3>::new(24, 12.0, 1.0, [1.0, 0.5, 0.0], FdOrder::Fd2)
        .with_times(std::f64::consts::FRAC_PI_2, 2)
}

struct Run {
    psi: Vec<c64>,
    lay: GridLayout<3>,
    /// max | |psi| - |psi_0| | / |psi_0|
    drift: f64,
}

fn lanczos_run(cx: &mut Ctx, sp: &Spec<3>, dec: BoxDecomp<3>, par: bool) -> Result<Run, String> {
    let g = sp.grid().map_err(e2s)?;
    let mut h = Schrodinger::new(
        &cx.team,
        g,
        dec,
        sp.order,
        sp.potential(),
        GridHaloOpts::default(),
    )
    .map_err(e2s)?
    .with_par(par);
    let lay = h.layout().clone();
    let mut psi = vec![c64::new(0.0, 0.0); lay.local_len()];
    fill_exact(&lay, sp, 0.0, &mut psi).map_err(e2s)?;
    let kopts = KrylovOpts::new(sp.m, sp.tol).with_par(par);
    let o = krylov::evolve(
        &mut h,
        &mut cx.comm,
        &mut psi,
        &sp.times(),
        &kopts,
        |_, _, _, _| Ok(()),
    )
    .map_err(e2s)?;
    let c = &o.stats.counts;
    Ok(Run {
        psi,
        lay,
        drift: c.max_norm_drift / c.norm0.unwrap_or(1.0),
    })
}

/// Root-only work, agreed: a closure that runs on PE 0 (where the gathered vectors are) and returns its check.
fn on_root(cx: &mut Ctx, f: impl FnOnce() -> R) -> R {
    let local = if cx.me == 0 { f() } else { Ok(()) };
    cx.agree(local)
}

fn tdse(cx: &mut Ctx) -> R {
    let sp = tdse_spec();
    sp.validate().map_err(e2s)?;
    let g = sp.grid().map_err(e2s)?;
    let dec = BoxDecomp::balanced(&g, cx.np, 1).map_err(e2s)?;
    let t_par = Instant::now();
    let run = lanczos_run(cx, &sp, dec.clone(), true)?;
    let t_par = t_par.elapsed().as_secs_f64();
    // error against the coherent state, below the spatial bound t max|tau| (+ 1e-11 for the time error at
    // tol = 1e-13 over the steps)
    let mut ex = vec![c64::new(0.0, 0.0); run.psi.len()];
    fill_exact(&run.lay, &sp, sp.t_end, &mut ex).map_err(e2s)?;
    let err = rel_diff(&mut cx.comm, &run.psi, &ex).map_err(e2s)?;
    let mut h = Schrodinger::new(
        &cx.team,
        g.clone(),
        dec.clone(),
        sp.order,
        sp.potential(),
        GridHaloOpts::default(),
    )
    .map_err(e2s)?;
    let bound =
        spatial_bound(&mut h, &mut cx.comm, &run.lay, &sp, sp.t_end, 9).map_err(e2s)? + 1e-11;
    drop(h);
    if cx.me == 0 {
        println!(
            "  tdse 24^3 pes {:?}: |u - u_exact|/|u| = {err:.4e}, bound t max|tau| = {bound:.4e}, relative norm drift {:.2e}",
            dec.pes, run.drift
        );
    }
    ensure!(
        err <= bound,
        "coherent-state error {err:e} above the bound {bound:e}"
    );
    // unitary propagation in exact arithmetic: the drift is rounding, about steps * m * eps
    ensure!(run.drift <= 1e-12, "norm drift {:e}", run.drift);
    let gp = gather_grid(&mut cx.comm, &run.lay, &run.psi).map_err(e2s)?;
    let d0 = gp.as_ref().map(|v| digest(v)).unwrap_or(0);
    // the driver compares this line across RAYON_NUM_THREADS and backends (tier 1: bitwise at fixed P)
    cx.digest("tdse-lanczos", d0);
    // par = false gives the same bits as the rayon kernels
    let t_ser = Instant::now();
    let r3 = lanczos_run(cx, &sp, dec.clone(), false)?;
    let t_ser = t_ser.elapsed().as_secs_f64();
    if cx.me == 0 {
        // informational (PE 0's wall time; the par run goes first and also warms the caches)
        println!("  tdse timing: par=true {t_par:.3} s, par=false {t_ser:.3} s");
    }
    let g3 = gather_grid(&mut cx.comm, &r3.lay, &r3.psi).map_err(e2s)?;
    on_root(cx, || {
        ensure!(
            g3.as_ref().map(|v| digest(v)) == Some(d0),
            "par=false: digest differs"
        );
        Ok(())
    })?;
    // tier 2: another decomposition at the same P (the first fitting one that differs from the balanced one, as
    // in `ckpt`), and the serial run: within max(1e-12, c tol) with c = 1e3 (the adaptive step choice depends on
    // reduction bits, which depend on the decomposition)
    let tier2 = 1e3 * sp.tol;
    if let Some(other) = decomps(&g, cx.np, 1).into_iter().find(|d| *d != dec) {
        let r4 = lanczos_run(cx, &sp, other.clone(), true)?;
        let g4 = gather_grid(&mut cx.comm, &r4.lay, &r4.psi).map_err(e2s)?;
        on_root(cx, || {
            let (Some(a), Some(b)) = (&g4, &gp) else {
                return Err("gather".into());
            };
            let d = rel_diff(&mut SerialComm, a, b).map_err(e2s)?;
            println!(
                "  tdse {:?} vs {:?}: rel diff {d:.3e} (tier 2 bound {tier2:e})",
                other.pes, dec.pes
            );
            ensure!(d <= tier2, "another decomposition: {d:e}");
            Ok(())
        })?;
    }
    let np = cx.np;
    on_root(cx, || {
        let Some(b) = &gp else {
            return Err("gather".into());
        };
        let mut hs = Schrodinger::serial(g.clone(), sp.order, sp.potential()).map_err(e2s)?;
        let sl = GridLayout::serial(&g).map_err(e2s)?;
        let mut ps = vec![c64::new(0.0, 0.0); sl.local_len()];
        fill_exact(&sl, &sp, 0.0, &mut ps).map_err(e2s)?;
        let mut ev = Evolver::new(KrylovOpts::new(sp.m, sp.tol)).map_err(e2s)?;
        let _ = ev
            .evolve(
                &mut hs,
                &mut SerialComm,
                &mut ps,
                &sp.times(),
                |_, _, _, _| Ok(()),
            )
            .map_err(e2s)?;
        let d = rel_diff(&mut SerialComm, b, &ps).map_err(e2s)?;
        println!("  tdse P={np} vs serial: rel diff {d:.3e} (tier 2 bound {tier2:e})");
        ensure!(d <= tier2, "serial: {d:e}");
        Ok(())
    })?;
    // CN against Lanczos on this grid (the time error only), and the CN norm drift
    let mut h = Schrodinger::new(
        &cx.team,
        g.clone(),
        dec,
        sp.order,
        sp.potential(),
        GridHaloOpts::default(),
    )
    .map_err(e2s)?;
    let mut a = vec![c64::new(0.0, 0.0); run.lay.local_len()];
    fill_exact(&run.lay, &sp, 0.0, &mut a).map_err(e2s)?;
    let mut b = a.clone();
    let times = sp.times();
    // 80 steps over the run
    let dt = sp.t_end / 80.0;
    let cn = TimeOpts::crank_nicolson(dt)
        .with_inner(LinearOpts::new(1e-14, 300))
        .with_monitor_norm(true);
    let cmp = compare(
        &mut h,
        &mut cx.comm,
        &mut a,
        &mut b,
        &times,
        &cn,
        &KrylovOpts::new(30, 1e-13),
        |_, _, _, _| Ok(()),
    )
    .map_err(|e| format!("{e:?}"))?;
    let c = &cmp.theta.stats.counts;
    let cdrift = c.max_monitor_drift / c.monitor0.unwrap_or(1.0);
    // the CN error: about (dt^2 / 12) t ||H^3 u|| / ||u||, of order 1e-2 on this grid at dt = T/80; the inner
    // tolerance 1e-14 per step keeps the drift at rounding
    let cbound = 5e-2;
    if cx.me == 0 {
        println!(
            "  CN dt={dt:.4} vs Lanczos: rel diff {:.3e} (bound {cbound:e}), CN norm drift {cdrift:.2e}, {} inner iterations / {} steps",
            cmp.rel_diff, c.inner_iters, c.steps
        );
    }
    ensure!(cdrift <= 1e-12, "CN norm drift {cdrift:e}");
    ensure!(cmp.rel_diff <= cbound, "CN vs Lanczos {:e}", cmp.rel_diff);
    Ok(())
}

// ------------------------------------------------------------------------------------------------ checkpoints

struct CkRun {
    gathered: Option<Vec<c64>>,
    resumed: bool,
}

fn ck_open(
    cx: &mut Ctx,
    sp: &Spec<3>,
    lay: &GridLayout<3>,
    kopts: &KrylovOpts,
    dir: &Path,
) -> Result<Checkpointer, CkptError> {
    // the identity: the library's (m, tol, times, ...) + the grid and decomposition + the case
    let mut ident = lay.identity();
    ident.extend(sp.entries());
    let cfg = CheckpointConfig::new(dir, 0x1a).with_sync(false);
    Checkpointer::new_with_entries(
        &mut cx.comm,
        cfg,
        lay.local_range().start,
        lay.local_len(),
        lay.global_len(),
        kopts,
        &sp.times(),
        ident,
    )
}

fn ck_run(
    cx: &mut Ctx,
    sp: &Spec<3>,
    dec: &BoxDecomp<3>,
    dir: &Path,
    stop_after: Option<u64>,
) -> Result<CkRun, String> {
    let g = sp.grid().map_err(e2s)?;
    let kopts = KrylovOpts::new(sp.m, 1e-10);
    let times = sp.times();
    let mut h = Schrodinger::new(
        &cx.team,
        g,
        dec.clone(),
        sp.order,
        sp.potential(),
        GridHaloOpts::default(),
    )
    .map_err(e2s)?;
    let lay = h.layout().clone();
    let mut ck = ck_open(cx, sp, &lay, &kopts, dir).map_err(e2s)?;
    let mut psi = vec![c64::new(0.0, 0.0); lay.local_len()];
    let start = match ck.load(&mut cx.comm, &mut psi).map_err(e2s)? {
        Resume::Resumed { start, .. } => Some(start),
        _ => {
            fill_exact(&lay, sp, 0.0, &mut psi).map_err(e2s)?;
            None
        }
    };
    let resumed = start.is_some();
    let mut ev = Evolver::new(kopts).map_err(e2s)?;
    let mut written = 0u64;
    let res = ev.evolve_resumable(
        &mut h,
        &mut cx.comm,
        &mut psi,
        &times,
        start,
        |_, _, _, _| Ok(()),
        |_, comm, at| {
            ck.write(comm, &at, None)?;
            written += 1;
            if stop_after == Some(written) {
                return Err("killed after a checkpoint".into());
            }
            Ok(())
        },
    );
    match (res, stop_after) {
        (Ok(_), None) => {}
        (Err(SolverError::Callback(_)), Some(_)) => {
            return Ok(CkRun {
                gathered: None,
                resumed,
            });
        }
        (r, _) => return Err(format!("unexpected result {:?}", r.err())),
    }
    let gathered = gather_grid(&mut cx.comm, &lay, &psi).map_err(e2s)?;
    Ok(CkRun { gathered, resumed })
}

fn ckpt(cx: &mut Ctx, dir: &Path) -> R {
    let sp = tdse_spec().with_times(std::f64::consts::FRAC_PI_2, 4);
    let g = sp.grid().map_err(e2s)?;
    let dec = BoxDecomp::balanced(&g, cx.np, 1).map_err(e2s)?;
    let (full_dir, kill_dir) = (
        dir.join(format!("full-{}", cx.np)),
        dir.join(format!("kill-{}", cx.np)),
    );
    if cx.me == 0 {
        // directories of an earlier run of this harness (created by it)
        let _ = std::fs::remove_dir_all(&full_dir);
        let _ = std::fs::remove_dir_all(&kill_dir);
    }
    cx.agree(Ok(()))?;
    let full = ck_run(cx, &sp, &dec, &full_dir, None)?;
    let first = ck_run(cx, &sp, &dec, &kill_dir, Some(2))?;
    let back = ck_run(cx, &sp, &dec, &kill_dir, None)?;
    ensure!(
        !full.resumed && !first.resumed && back.resumed,
        "resume pattern {} {} {}",
        full.resumed,
        first.resumed,
        back.resumed
    );
    on_root(cx, || {
        let (Some(a), Some(b)) = (&full.gathered, &back.gathered) else {
            return Err("gather".into());
        };
        ensure!(
            digest(a) == digest(b),
            "the resumed run differs from the uninterrupted one"
        );
        println!(
            "  ckpt: killed after 2 checkpoints, resumed: bitwise equal to the uninterrupted run"
        );
        Ok(())
    })?;
    if let Some(a) = &full.gathered {
        cx.digest("ckpt-final", digest(a));
    }
    // another decomposition of the same grid at the same P is refused (the decomposition is in the identity)
    let fits = decomps(&g, cx.np, 1);
    if let Some(od) = fits.iter().find(|d| **d != dec).cloned() {
        let lay = GridLayout::new(&g, &od, cx.me).map_err(e2s)?;
        let kopts = KrylovOpts::new(sp.m, 1e-10);
        let mut ck = ck_open(cx, &sp, &lay, &kopts, &full_dir).map_err(e2s)?;
        let mut psi = vec![c64::new(0.0, 0.0); lay.local_len()];
        let got = ck.load(&mut cx.comm, &mut psi);
        let ok = matches!(
            got,
            Err(CkptError::OptsMismatch) | Err(CkptError::LayoutMismatch)
        );
        if cx.me == 0 {
            println!(
                "  ckpt: decomposition {:?} on a checkpoint of {:?}: {got:?}",
                od.pes, dec.pes
            );
        }
        ensure!(
            ok,
            "a checkpoint of another decomposition was not refused: {got:?}"
        );
        // the same through for_operator alone (the layout's identity entries are recorded without the caller's
        // help): a block written under `dec` is refused under `od`, and read back under `dec`
        let fo_dir = dir.join(format!("for-operator-{}", cx.np));
        if cx.me == 0 {
            let _ = std::fs::remove_dir_all(&fo_dir);
        }
        cx.agree(Ok(()))?;
        let lay_a = GridLayout::new(&g, &dec, cx.me).map_err(e2s)?;
        let open = |cx: &mut Ctx, l: &GridLayout<3>| {
            let cfg = CheckpointConfig::new(&fo_dir, 0x1b).with_sync(false);
            Checkpointer::for_operator(&mut cx.comm, cfg, l, &kopts, &sp.times())
        };
        let block = seeded(&lay_a, 5);
        open(cx, &lay_a)
            .map_err(e2s)?
            .write_blocks(&mut cx.comm, &block, &[], None)
            .map_err(e2s)?;
        let mut out = vec![c64::new(0.0, 0.0); lay.local_len()];
        let got = open(cx, &lay)
            .map_err(e2s)?
            .load_blocks(&mut cx.comm, &mut out);
        if cx.me == 0 {
            println!(
                "  ckpt: for_operator, decomposition {:?} on a checkpoint of {:?}: {got:?}",
                od.pes, dec.pes
            );
        }
        ensure!(
            matches!(got, Err(CkptError::OptsMismatch)),
            "for_operator: another decomposition was not refused: {got:?}"
        );
        let mut back = vec![c64::new(0.0, 0.0); lay_a.local_len()];
        let got = open(cx, &lay_a)
            .map_err(e2s)?
            .load_blocks(&mut cx.comm, &mut back);
        ensure!(
            matches!(got, Ok(BlockResume::Resumed { .. })) && digest(&back) == digest(&block),
            "for_operator: the same decomposition did not resume: {got:?}"
        );
        if cx.me == 0 {
            let _ = std::fs::remove_dir_all(&fo_dir);
        }
    }
    Ok(())
}

// ------------------------------------------------------------------------------------------------ restart

/// The restart case: the Lanczos run of `ckpt` with tol 1e-12 (the tier-2 bound below is `1e3 tol`, as `tdse`'s).
fn restart_spec() -> (Spec<3>, KrylovOpts) {
    let sp = tdse_spec().with_times(std::f64::consts::FRAC_PI_2, 4);
    let m = sp.m;
    (sp, KrylovOpts::new(m, 1e-12))
}

/// One checkpointed run on `dec`: the checkpointer records the layout's identity and boxes; `resume` loads through
/// the redistributing path. Returns the gathered result (root), how it started, and the PE count it came from.
fn rs_run(
    cx: &mut Ctx,
    kind: &str,
    dec: &BoxDecomp<3>,
    dir: &Path,
    stop_after: Option<u64>,
) -> Result<(Option<Vec<c64>>, &'static str, usize), String> {
    if kind == "cn" {
        return rs_run_cn(cx, dec, dir, stop_after);
    }
    let (sp, kopts) = restart_spec();
    let g = sp.grid().map_err(e2s)?;
    let times = sp.times();
    let mut h = Schrodinger::new(
        &cx.team,
        g,
        dec.clone(),
        sp.order,
        sp.potential(),
        GridHaloOpts::default(),
    )
    .map_err(e2s)?;
    let lay = h.layout().clone();
    let cfg = CheckpointConfig::new(dir, 0x1c).with_sync(false);
    let mut ck =
        Checkpointer::for_region_map(&mut cx.comm, cfg, &lay, &kopts, &times).map_err(e2s)?;
    let mut psi = vec![c64::new(0.0, 0.0); lay.local_len()];
    let (start, how, from) = match ck.load_remap(&mut cx.comm, &lay, &mut psi).map_err(e2s)? {
        Resume::Resumed { start, .. } => (Some(start), "resumed", cx.np),
        Resume::Remapped { start, from_np, .. } => (Some(start), "remapped", from_np),
        _ => {
            fill_exact(&lay, &sp, 0.0, &mut psi).map_err(e2s)?;
            (None, "fresh", cx.np)
        }
    };
    let mut ev = Evolver::new(kopts).map_err(e2s)?;
    let mut written = 0u64;
    let res = ev.evolve_resumable(
        &mut h,
        &mut cx.comm,
        &mut psi,
        &times,
        start,
        |_, _, _, _| Ok(()),
        |_, comm, at| {
            ck.write(comm, &at, None)?;
            written += 1;
            if stop_after == Some(written) {
                return Err("killed after a checkpoint".into());
            }
            Ok(())
        },
    );
    match (res, stop_after) {
        (Ok(_), None) => {}
        (Err(SolverError::Callback(_)), Some(_)) => return Ok((None, how, from)),
        (r, _) => return Err(format!("unexpected result {:?}", r.err())),
    }
    let gathered = gather_grid(&mut cx.comm, &lay, &psi).map_err(e2s)?;
    Ok((gathered, how, from))
}

/// The CN leg of the restart case: Crank-Nicolson (`dt = T / 40`, inner rtol 1e-12) on the same grid through
/// `Checkpointer::for_time` / `write_time` / `load_time_remap`, a checkpoint every 5 steps.
fn rs_run_cn(
    cx: &mut Ctx,
    dec: &BoxDecomp<3>,
    dir: &Path,
    stop_after: Option<u64>,
) -> Result<(Option<Vec<c64>>, &'static str, usize), String> {
    use lamellar_solvers::checkpoint::TimeResume;
    use lamellar_solvers::time::{Integrator, UnitaryProblem};
    let (sp, _) = restart_spec();
    let g = sp.grid().map_err(e2s)?;
    let times = sp.times();
    let h = Schrodinger::new(
        &cx.team,
        g,
        dec.clone(),
        sp.order,
        sp.potential(),
        GridHaloOpts::default(),
    )
    .map_err(e2s)?;
    let lay = h.layout().clone();
    let opts = TimeOpts::crank_nicolson(sp.t_end / 40.0).with_inner(LinearOpts::new(1e-12, 300));
    let cfg = CheckpointConfig::new(dir, 0x1d).with_sync(false);
    let mut ck = Checkpointer::for_time(&mut cx.comm, cfg, &lay, &opts, &times).map_err(e2s)?;
    let mut psi = vec![c64::new(0.0, 0.0); lay.local_len()];
    let (start, how, from) = match ck
        .load_time_remap(&mut cx.comm, &lay, &mut psi)
        .map_err(e2s)?
    {
        TimeResume::Resumed { start, .. } => (Some(start), "resumed", cx.np),
        TimeResume::Remapped { start, from_np, .. } => (Some(start), "remapped", from_np),
        _ => {
            fill_exact(&lay, &sp, 0.0, &mut psi).map_err(e2s)?;
            (None, "fresh", cx.np)
        }
    };
    let mut prob = UnitaryProblem::new(h);
    let mut integ = Integrator::<c64>::new(opts, lay.local_len()).map_err(e2s)?;
    let mut m =
        Jacobi::new_agreed(&mut cx.comm, &integ.theta_system(prob.generator())).map_err(e2s)?;
    let mut written = 0u64;
    let res = integ.run_resumable(
        &mut prob,
        &mut m,
        &mut cx.comm,
        &mut psi,
        &times,
        start,
        |_, _, _, _| Ok(()),
        |_, comm, at| {
            if at.cursor.step % 5 == 0 {
                ck.write_time(comm, &at, None)?;
                written += 1;
                if stop_after == Some(written) {
                    return Err("killed after a checkpoint".into());
                }
            }
            Ok(())
        },
    );
    match (res, stop_after) {
        (Ok(_), None) => {}
        (Err(SolverError::Callback(_)), Some(_)) => return Ok((None, how, from)),
        (r, _) => return Err(format!("unexpected result {:?}", r.err())),
    }
    let gathered = gather_grid(&mut cx.comm, &lay, &psi).map_err(e2s)?;
    Ok((gathered, how, from))
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let t = to.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_dir(&e.path(), &t)?;
        } else {
            std::fs::copy(e.path(), &t)?;
        }
    }
    Ok(())
}

/// The redistributing restart (a checkpoint resumed on another decomposition), in two launches:
///
/// - `restart DIR write` (P = 4 in the drivers): an uninterrupted run (its gathered result saved as `ref.bin`) and
///   a run killed after 2 checkpoints, on the balanced decomposition.
/// - `restart DIR resume` (any P): a copy of the killed run's directory resumed on this P's balanced decomposition,
///   and on another fitting decomposition at this P: the same P and decomposition as the writer resumes bitwise;
///   any other is redistributed and agrees with the uninterrupted run to the tier-2 bound `1e3 tol` (relative).
fn restart(cx: &mut Ctx, dir: &Path, mode: &str) -> R {
    let (sp, kopts) = restart_spec();
    let g = sp.grid().map_err(e2s)?;
    let dec = BoxDecomp::balanced(&g, cx.np, 1).map_err(e2s)?;
    let tier2 = 1e3 * kopts.tol;
    for kind in ["lanczos", "cn"] {
        // the Lanczos leg keeps the original names; the CN leg (time checkpoints) is suffixed
        let sfx = if kind == "cn" { "-cn" } else { "" };
        let refp = dir.join(format!("ref{sfx}.bin"));
        let full_d = dir.join(format!("full{sfx}"));
        let kill_d = dir.join(format!("kill{sfx}"));
        restart_leg(
            cx, kind, &dec, &g, dir, mode, &refp, &full_d, &kill_d, tier2,
        )?;
    }
    Ok(())
}

/// One leg of [`restart`] (`kind`: `lanczos` or `cn`).
#[allow(clippy::too_many_arguments)]
fn restart_leg(
    cx: &mut Ctx,
    kind: &str,
    dec: &BoxDecomp<3>,
    g: &Grid<3>,
    dir: &Path,
    mode: &str,
    refp: &Path,
    full_d: &Path,
    kill_d: &Path,
    tier2: f64,
) -> R {
    let label = if kind == "cn" {
        "restart-cn"
    } else {
        "restart"
    };
    match mode {
        "write" => {
            if cx.me == 0 {
                let _ = std::fs::remove_dir_all(full_d);
                let _ = std::fs::remove_dir_all(kill_d);
                let _ = std::fs::create_dir_all(dir);
            }
            cx.agree(Ok(()))?;
            let (full, _, _) = rs_run(cx, kind, dec, full_d, None)?;
            let (_, how, _) = rs_run(cx, kind, dec, kill_d, Some(2))?;
            ensure!(how == "fresh", "the killed run started {how}");
            let np = cx.np;
            on_root(cx, || {
                let Some(a) = &full else {
                    return Err("gather".into());
                };
                let mut bytes = Vec::with_capacity(16 * a.len());
                for v in a {
                    bytes.extend_from_slice(&v.re.to_le_bytes());
                    bytes.extend_from_slice(&v.im.to_le_bytes());
                }
                std::fs::write(refp, bytes).map_err(e2s)?;
                println!(
                    "  {label}: wrote the reference and a run killed after 2 checkpoints at P={} {:?}",
                    np, dec.pes
                );
                Ok(())
            })?;
            if let Some(a) = &full {
                cx.digest(&format!("{label}-ref"), digest(a));
            }
            if cx.me == 0 {
                let _ = std::fs::remove_dir_all(full_d);
            }
            Ok(())
        }
        "resume" => {
            let mut cases = vec![dec.clone()];
            if let Some(od) = decomps(g, cx.np, 1).into_iter().find(|d| d != dec) {
                cases.push(od);
            }
            for (ci, d) in cases.iter().enumerate() {
                let rdir = dir.join(format!(
                    "resume{sfx}-{}-{ci}",
                    cx.np,
                    sfx = if kind == "cn" { "-cn" } else { "" }
                ));
                let r = if cx.me == 0 {
                    let _ = std::fs::remove_dir_all(&rdir);
                    copy_dir(kill_d, &rdir).map_err(e2s)
                } else {
                    Ok(())
                };
                cx.agree(r)?;
                let (got, how, from) = rs_run(cx, kind, d, &rdir, None)?;
                let np = cx.np;
                on_root(cx, || {
                    let Some(b) = &got else {
                        return Err("gather".into());
                    };
                    let bytes = std::fs::read(refp).map_err(e2s)?;
                    let a: Vec<c64> = bytes
                        .as_chunks::<16>()
                        .0
                        .iter()
                        .map(|c| {
                            let w = |i: usize| {
                                f64::from_le_bytes(c[i..i + 8].try_into().unwrap_or([0; 8]))
                            };
                            c64::new(w(0), w(8))
                        })
                        .collect();
                    ensure!(
                        a.len() == b.len(),
                        "reference length {} vs {}",
                        a.len(),
                        b.len()
                    );
                    let diff = rel_diff(&mut SerialComm, b, &a).map_err(e2s)?;
                    let bitwise = digest(&a) == digest(b);
                    println!(
                        "  {label}: P=4 -> P={np} {:?}: {how} from P={from}, rel diff {diff:.3e} (tier 2 bound {tier2:e}), bitwise {bitwise}",
                        d.pes
                    );
                    if how == "resumed" {
                        ensure!(bitwise, "a same-layout resume is not bitwise");
                    } else {
                        ensure!(
                            how == "remapped" && from == 4,
                            "expected a remap from P=4, got {how} from {from}"
                        );
                        ensure!(
                            diff <= tier2,
                            "remapped resume: rel diff {diff:e} above {tier2:e}"
                        );
                    }
                    Ok(())
                })?;
                if cx.me == 0 {
                    let _ = std::fs::remove_dir_all(&rdir);
                }
            }
            Ok(())
        }
        _ => Err(format!("restart: unknown mode {mode} (write | resume)")),
    }
}

// ------------------------------------------------------------------------------------------------ wave

/// Case 4 smoke, distributed: leapfrog and Newmark from a standing wave on 16^3 (FD2) and 12^3 (FD4): the report's
/// checks pass; leapfrog (no reductions in the step) equals the serial run bitwise, Newmark (CG inner solves)
/// agrees with it to the tier-2 bound 1e-10 relative (`c tol` with the inner tolerance 1e-13 and `c = 1e3`).
fn wave(cx: &mut Ctx) -> R {
    use lamellar_pde::cases::wave_box::{self, Wave};
    use lamellar_solvers::time::Scheme;
    for (n, order) in [(16, FdOrder::Fd2), (16, FdOrder::Fd4)] {
        for scheme in [
            Scheme::Leapfrog,
            Scheme::Newmark {
                beta: 0.25,
                gamma: 0.5,
            },
        ] {
            let sp = wave_box::Spec::<3>::new(n, [1, 1, 2], order).with_scheme(scheme);
            let g = sp.grid().map_err(e2s)?;
            let w = if order == FdOrder::Fd2 { 1 } else { 2 };
            let dec = BoxDecomp::balanced(&g, cx.np, w).map_err(e2s)?;
            let mut wv =
                Wave::new(&cx.team, &sp, dec.clone(), GridHaloOpts::default()).map_err(e2s)?;
            let (rep, u) = wave_box::run(&mut wv, &mut cx.comm, &sp).map_err(e2s)?;
            let lay = wv.layout().clone();
            let gu = gather_grid(&mut cx.comm, &lay, &u).map_err(e2s)?;
            let ok = rep.passed();
            on_root(cx, || {
                let Some(a) = &gu else {
                    return Err("gather".into());
                };
                let mut ws = Wave::serial(&sp).map_err(e2s)?;
                let (_, us) = wave_box::run(&mut ws, &mut SerialComm, &sp).map_err(e2s)?;
                let d = rel_diff(&mut SerialComm, a, &us).map_err(e2s)?;
                let bitwise = digest(a) == digest(&us);
                println!(
                    "  wave {n}^3 {order:?} {scheme:?} pes {:?}: {} vs serial rel diff {d:.3e} bitwise {bitwise}",
                    dec.pes,
                    rep.to_json()
                );
                ensure!(ok, "wave report failed");
                if scheme == Scheme::Leapfrog {
                    ensure!(bitwise, "leapfrog: distributed differs from serial");
                } else {
                    ensure!(d <= 1e-10, "Newmark: distributed vs serial {d:e}");
                }
                Ok(())
            })?;
            if let Some(a) = &gu {
                cx.digest(
                    &format!("wave-{n}-{order:?}-{scheme:?}")
                        .replace([' ', '{', '}', ':', ','], ""),
                    digest(a),
                );
            }
        }
    }
    Ok(())
}

// ------------------------------------------------------------------------------------------------ multigrid

/// The `-Δ_h` (FD2, zero Dirichlet) level operator of `g`: serial, or distributed under `dec`.
fn mg_op<const D: usize>(
    team: Option<&Arc<LamellarTeam>>,
    g: &Grid<D>,
    dec: &BoxDecomp<D>,
) -> Result<lamellar_pde::mg::LevelOp, lamellar_pde::error::PdeError<std::convert::Infallible>> {
    let lap = Laplacian::fd2(g);
    Ok(match team {
        Some(t) => Box::new(Shifted::new(
            StencilOperator::new(
                t,
                g.clone(),
                dec.clone(),
                lap,
                Homogeneous,
                GridHaloOpts::default(),
            )?,
            -1.0,
            0.0,
        )),
        None => Box::new(Shifted::new(
            StencilOperator::serial(g.clone(), lap, Homogeneous)?,
            -1.0,
            0.0,
        )),
    })
}

/// `cycles` V-cycles of `mg` on `a x = b` from 0 (x += M^-1 (b - A x)); returns x and the residual norms
/// (local sums of squares are reduced with `comm`).
fn mg_cycles<C: lamellar_solvers::comm::Comm>(
    a: &mut lamellar_pde::mg::LevelOp,
    mg: &mut lamellar_solvers::linear::mg::Multigrid<f64, std::convert::Infallible>,
    comm: &mut C,
    b: &[f64],
    cycles: usize,
) -> Result<(Vec<f64>, Vec<f64>), String> {
    use lamellar_solvers::linear::Preconditioner;
    let n = b.len();
    let (mut x, mut r, mut z) = (vec![0.0; n], b.to_vec(), vec![0.0; n]);
    let mut norms = Vec::new();
    for c in 0..=cycles {
        let mut ss = [r.iter().map(|v| v * v).sum::<f64>()];
        comm.allreduce_sum(&mut ss).map_err(e2s)?;
        norms.push(ss[0].sqrt());
        if c == cycles {
            break;
        }
        mg.apply_inv(&r, &mut z).map_err(e2s)?;
        x.iter_mut().zip(&z).for_each(|(a, b)| *a += b);
        a.apply(&x, &mut r).map_err(e2s)?;
        r.iter_mut().zip(b).for_each(|(r, b)| *r = b - *r);
    }
    Ok((x, norms))
}

/// The multigrid options of the `mg` and `ma` modes: the defaults (agglomeration and the direct coarsest solve on), or
/// with `PDE_GMG_OPTOUT=1` the opt-out (`agglomerate = None`, `coarse_direct = 0`: the first preview's hierarchy,
/// whose digests it reproduces).
fn gmg_default() -> lamellar_pde::mg::GmgOpts {
    let o = lamellar_pde::mg::GmgOpts::default();
    if std::env::var("PDE_GMG_OPTOUT").is_ok_and(|v| v == "1") {
        o.with_agglomerate(None).with_coarse_direct(0)
    } else {
        o
    }
}

/// [`gmg_default`] with the smoother of `PDE_MA_SMOOTHER` (the `ma-scale` comparisons): `jacobi` (unset: the
/// default, damped Jacobi 0.8), `rb`, or `cheb[:degree[:lower[:upper[:steps[:lanczos|power]]]]]`.
fn ma_gmg() -> Result<lamellar_pde::mg::GmgOpts, String> {
    use lamellar_pde::mg::{Chebyshev, ChebyshevBound, Smoother};
    let o = gmg_default();
    let Ok(v) = std::env::var("PDE_MA_SMOOTHER") else {
        return Ok(o);
    };
    let mut it = v.split(':');
    let s = match it.next().unwrap_or("") {
        "jacobi" => Smoother::Jacobi { omega: 0.8 },
        "rb" => Smoother::RedBlack,
        "cheb" => {
            let mut num = |d: f64| -> Result<f64, String> {
                it.next().map_or(Ok(d), |t| {
                    t.parse().map_err(|_| format!("PDE_MA_SMOOTHER: bad {t}"))
                })
            };
            let (deg, lo, hi, steps) = (num(2.0)?, num(0.1)?, num(1.1)?, num(10.0)?);
            let bound = match it.next().unwrap_or("lanczos") {
                "lanczos" => ChebyshevBound::Lanczos,
                "power" => ChebyshevBound::Power,
                b => return Err(format!("PDE_MA_SMOOTHER: bound {b}: lanczos | power")),
            };
            Smoother::Chebyshev(
                Chebyshev::default()
                    .with_degree(deg as u32)
                    .with_interval(lo, hi)
                    .with_steps(steps as u32)
                    .with_bound(bound),
            )
        }
        t => return Err(format!("PDE_MA_SMOOTHER {t}: jacobi | rb | cheb[:...]")),
    };
    Ok(o.with_smoother(s))
}

/// Geometric multigrid, distributed: Poisson `-Δ_h u = f` (FD2) on 31^3 under every decomposition of this PE count.
/// Four red-black V(2,2) cycles: the gathered iterate equals bitwise that of the serial hierarchy with the same
/// number of levels (the cycle has no reductions; coarsening stops earlier on more PEs), and the residual contracts
/// by `< 0.2` per cycle. PCG with the damped-Jacobi cycle reaches 1e-10 in at most 12 iterations (with at least 3
/// levels; more PEs than the grid can coarsen under leave fewer until coarse levels are agglomerated) and agrees
/// with the serial PCG to the tier-2 bound 1e-7 relative (`c tol`, `c = 1e3`).
fn mg(cx: &mut Ctx) -> R {
    use lamellar_pde::mg::{Smoother, hierarchy, serial_hierarchy};
    use lamellar_solvers::linear::cg;
    use lamellar_solvers::linear::mg::{MgOpts, Multigrid};
    let g = Grid::<3>::cube(31, 0.0, 1.0, Boundary::Dirichlet).map_err(e2s)?;
    let cycles = 4;
    for dec in decomps(&g, cx.np, 1) {
        for (smoother, hpd) in [
            (Smoother::RedBlack, false),
            (Smoother::Jacobi { omega: 0.8 }, true),
        ] {
            let opts = gmg_default().with_smoother(smoother).with_spd(hpd);
            let np = cx.np;
            let team = cx.team.clone();
            let h = hierarchy(&cx.team, &g, &dec, &opts, |g, d| mg_op(Some(&team), g, d))
                .map_err(e2s)?;
            let levels = h.len();
            let mut m = Multigrid::new(h, MgOpts::default().with_hpd(hpd)).map_err(e2s)?;
            let mut a = mg_op(Some(&team), &g, &dec).map_err(e2s)?;
            let lay = GridLayout::new(&g, &dec, cx.me).map_err(e2s)?;
            let mut b = vec![0.0; lay.local_len()];
            field::fill_indexed(&lay, &mut b, |k, _| seed::normal(17, 0, k)).map_err(e2s)?;
            let (x, its) = if hpd {
                let mut x = vec![0.0; b.len()];
                let o = cg(
                    &mut *a,
                    &mut m,
                    &mut cx.comm,
                    &b,
                    &mut x,
                    &LinearOpts::new(1e-10, 100),
                )
                .map_err(e2s)?;
                (x, vec![o.stats.counts.iters as f64])
            } else {
                mg_cycles(&mut a, &mut m, &mut cx.comm, &b, cycles)?
            };
            let gx = gather_grid(&mut cx.comm, &lay, &x).map_err(e2s)?;
            let gb = gather_grid(&mut cx.comm, &lay, &b).map_err(e2s)?;
            on_root(cx, || {
                let (Some(x), Some(b)) = (&gx, &gb) else {
                    return Err("gather".into());
                };
                let dec1 = BoxDecomp::new([1; 3]);
                // the same levels as the distributed hierarchy (its coarsening may stop earlier)
                // and its coarsest-level treatment (`hierarchy` solves it directly only on one PE)
                let mut sopts = opts.clone().with_max_levels(levels);
                if np > 1 {
                    sopts = sopts.with_coarse_direct(0);
                }
                let hs = serial_hierarchy(&g, &sopts, |g, _| {
                    mg_op(None, g, &dec1)
                        .map_err(|_| lamellar_pde::error::PdeLocalError::Invalid("serial level"))
                })
                .map_err(e2s)?;
                let mut ms = Multigrid::new(hs, MgOpts::default().with_hpd(hpd)).map_err(e2s)?;
                let mut a1 = mg_op(None, &g, &dec1).map_err(e2s)?;
                if hpd {
                    let mut xs = vec![0.0; b.len()];
                    let o = cg(
                        &mut *a1,
                        &mut ms,
                        &mut SerialComm,
                        b,
                        &mut xs,
                        &LinearOpts::new(1e-10, 100),
                    )
                    .map_err(e2s)?;
                    let d = rel_diff(&mut SerialComm, x, &xs).map_err(e2s)?;
                    println!(
                        "  mg 31^3 pes {:?} {levels} levels Jacobi PCG: {} iterations (serial {}), vs serial rel diff {d:.3e}",
                        dec.pes, its[0], o.stats.counts.iters
                    );
                    // the iteration bound needs a real hierarchy: on many PEs the 31^3 grid stops coarsening early
                    // (one level at 16 x 2 x 1) until coarse levels are agglomerated
                    ensure!(levels < 3 || its[0] <= 12.0, "PCG: {} iterations", its[0]);
                    ensure!(d <= 1e-7, "PCG: distributed vs serial {d:e}");
                } else {
                    let (xs, _) = mg_cycles(&mut a1, &mut ms, &mut SerialComm, b, cycles)?;
                    let f = (its[cycles] / its[0]).powf(1.0 / cycles as f64);
                    let bitwise = digest(x) == digest(&xs);
                    println!(
                        "  mg 31^3 pes {:?} {levels} levels red-black V(2,2): factor {f:.3} bitwise {bitwise}",
                        dec.pes
                    );
                    ensure!(f < 0.2, "V-cycle factor {f}");
                    ensure!(bitwise, "V-cycle: distributed differs from serial");
                }
                Ok(())
            })?;
            if !hpd && let Some(x) = &gx {
                cx.digest(
                    &format!(
                        "mg-31-redblack-{}",
                        dec.pes.map(|p| p.to_string()).join("x")
                    ),
                    digest(x),
                );
            }
        }
    }
    Ok(())
}

/// Coarse-level agglomeration, distributed: Poisson (FD2) on 31^3 and on 63x31x31 under every decomposition
/// of this PE count, with agglomeration forced early (`min_local` 64, `target_local` 128, so that 8 or more PEs pass
/// through a sub-team before one PE) and the coarsest grid solved directly. Four red-black V(2,2) cycles: the
/// gathered iterate equals bitwise that of the serial hierarchy with the same levels (all of them: agglomeration
/// coarsens to the end on every PE count), so the digest is the same for every PE count and decomposition; the
/// factor is < 0.2. Jacobi PCG reaches 1e-10 in at most 12 iterations.
fn mg_agg(cx: &mut Ctx) -> R {
    use lamellar_pde::mg::{
        Agglomeration, GmgOpts, Smoother, agglomerated_hierarchy, serial_hierarchy,
    };
    use lamellar_solvers::linear::cg;
    use lamellar_solvers::linear::mg::{MgOpts, Multigrid};
    let cycles = 4;
    let agg = Agglomeration::default()
        .with_min_local(64)
        .with_target_local(128);
    for g in [
        Grid::<3>::cube(31, 0.0, 1.0, Boundary::Dirichlet).map_err(e2s)?,
        Grid::<3>::new(
            [63, 31, 31],
            [0.0; 3],
            [1.0, 0.5, 0.5],
            [Boundary::Dirichlet; 3],
        )
        .map_err(e2s)?,
    ] {
        for dec in decomps(&g, cx.np, 1) {
            for (smoother, hpd) in [
                (Smoother::RedBlack, false),
                (Smoother::Jacobi { omega: 0.8 }, true),
            ] {
                let opts = GmgOpts::default()
                    .with_smoother(smoother)
                    .with_spd(hpd)
                    .with_agglomerate(Some(agg))
                    .with_coarse_direct(512);
                let team = cx.team.clone();
                let h = agglomerated_hierarchy(&cx.team, &g, &dec, &opts, mg_op).map_err(e2s)?;
                let levels = h.len();
                let mopts = MgOpts::default().with_hpd(hpd);
                let mut m = Multigrid::new(h, mopts.clone()).map_err(e2s)?;
                let mut a = mg_op(Some(&team), &g, &dec).map_err(e2s)?;
                let lay = GridLayout::new(&g, &dec, cx.me).map_err(e2s)?;
                let mut b = vec![0.0; lay.local_len()];
                field::fill_indexed(&lay, &mut b, |k, _| seed::normal(17, 0, k)).map_err(e2s)?;
                let (x, its) = if hpd {
                    let mut x = vec![0.0; b.len()];
                    let o = cg(
                        &mut *a,
                        &mut m,
                        &mut cx.comm,
                        &b,
                        &mut x,
                        &LinearOpts::new(1e-10, 100),
                    )
                    .map_err(e2s)?;
                    (x, vec![o.stats.counts.iters as f64])
                } else {
                    mg_cycles(&mut a, &mut m, &mut cx.comm, &b, cycles)?
                };
                let gx = gather_grid(&mut cx.comm, &lay, &x).map_err(e2s)?;
                let gb = gather_grid(&mut cx.comm, &lay, &b).map_err(e2s)?;
                let tag = format!("{:?}", g.n)
                    .replace([' ', '[', ']'], "")
                    .replace(',', "x");
                on_root(cx, || {
                    let (Some(x), Some(b)) = (&gx, &gb) else {
                        return Err("gather".into());
                    };
                    let dec1 = BoxDecomp::new([1; 3]);
                    let sopts = opts.clone().with_max_levels(levels);
                    let hs = serial_hierarchy(&g, &sopts, |g, _| {
                        mg_op(None, g, &dec1).map_err(|_| {
                            lamellar_pde::error::PdeLocalError::Invalid("serial level")
                        })
                    })
                    .map_err(e2s)?;
                    ensure!(hs.len() == levels, "serial levels {} vs {levels}", hs.len());
                    let mut ms = Multigrid::new(hs, mopts.clone()).map_err(e2s)?;
                    let mut a1 = mg_op(None, &g, &dec1).map_err(e2s)?;
                    if hpd {
                        let mut xs = vec![0.0; b.len()];
                        let o = cg(
                            &mut *a1,
                            &mut ms,
                            &mut SerialComm,
                            b,
                            &mut xs,
                            &LinearOpts::new(1e-10, 100),
                        )
                        .map_err(e2s)?;
                        let d = rel_diff(&mut SerialComm, x, &xs).map_err(e2s)?;
                        println!(
                            "  mg-agg {tag} pes {:?} {levels} levels Jacobi PCG: {} iterations (serial {}), vs serial rel diff {d:.3e}",
                            dec.pes, its[0], o.stats.counts.iters
                        );
                        ensure!(its[0] <= 12.0, "PCG: {} iterations", its[0]);
                        ensure!(d <= 1e-7, "PCG: distributed vs serial {d:e}");
                    } else {
                        let (xs, _) = mg_cycles(&mut a1, &mut ms, &mut SerialComm, b, cycles)?;
                        let f = (its[cycles] / its[0]).powf(1.0 / cycles as f64);
                        let bitwise = digest(x) == digest(&xs);
                        println!(
                            "  mg-agg {tag} pes {:?} {levels} levels red-black V(2,2): factor {f:.3} bitwise {bitwise}",
                            dec.pes
                        );
                        ensure!(f < 0.2, "V-cycle factor {f}");
                        ensure!(bitwise, "V-cycle: distributed differs from serial");
                    }
                    Ok(())
                })?;
                if !hpd && let Some(x) = &gx {
                    // the same digest for every decomposition and PE count (one hierarchy)
                    cx.digest(&format!("mg-agg-{tag}-redblack"), digest(x));
                }
            }
        }
    }
    Ok(())
}

// ------------------------------------------------------------------------------------------------ Monge-Ampère

/// Case 2, distributed, under every decomposition of this PE count (boxes at least 2 wide): the residual and the
/// Jacobian product of `MongeAmpere9` and `MongeAmpereWide { w: 2 }` at a seeded iterate equal the serial ones
/// bitwise (pointwise arithmetic after one halo exchange), and the solved cases (9-point `Smooth`, wide `Degenerate`,
/// n = 31) agree with the serial solves (Newton to 1e-10; the inner solves' reductions differ, and `BlockIlu0` drops
/// the couplings between PEs, so this is tier 2): to 1e-7 relative for the 9-point case and 1e-6 for the
/// degenerate one, whose Jacobian is nearly singular where `f = 0`.
fn ma(cx: &mut Ctx) -> R {
    use lamellar_pde::cases::monge_ampere::{CaseProblem, Exact, MaScheme, Spec, run_with};
    use lamellar_solvers::linear::Preconditioner;
    use lamellar_solvers::linear::mg::MgOpts;
    use lamellar_solvers::nonlinear::NonlinearProblem;
    // one 9-point GMG V-cycle at the linearization: with agglomeration (the default) the distributed hierarchy has
    // the serial one's levels and injected coefficients, so the cycle is the serial one bitwise
    let optout = std::env::var("PDE_GMG_OPTOUT").is_ok_and(|v| v == "1");
    let cycle = |p: &CaseProblem, r: &[f64]| -> Result<Option<Vec<f64>>, String> {
        let CaseProblem::Nine(m9) = p else {
            return Ok(None);
        };
        let mut m = m9.gmg(&gmg_default(), MgOpts::default()).map_err(e2s)?;
        let mut z = vec![0.0; r.len()];
        let Ok(()) = m.apply_inv(r, &mut z);
        Ok(Some(z))
    };
    for (exact, scheme) in [
        (Exact::Smooth, MaScheme::NinePoint),
        (Exact::Degenerate, MaScheme::Wide { w: 2 }),
    ] {
        let sp = Spec::new(31, exact, scheme);
        let g = sp.grid().map_err(e2s)?;
        for dec in decomps(&g, cx.np, 2) {
            let mut p = CaseProblem::new(&cx.team, &sp, dec.clone()).map_err(e2s)?;
            let lay = p.layout().clone();
            let mut v = vec![0.0; lay.local_len()];
            field::fill_indexed(&lay, &mut v, |k, x| {
                exact.u(x) + 1e-3 * seed::normal(5, 0, k)
            })
            .map_err(e2s)?;
            let mut f = vec![0.0; v.len()];
            let Ok(()) = p.residual(&v, &mut f);
            let Ok(()) = p.linearize(&v);
            let mut jv = vec![0.0; v.len()];
            let Ok(()) = p.apply_jacobian(&f, &mut jv);
            let z = cycle(&p, &f)?;
            let gz = match &z {
                Some(z) => gather_grid(&mut cx.comm, &lay, z).map_err(e2s)?,
                None => None,
            };
            let (rep, u) = run_with(&mut p, &mut cx.comm, &sp, &gmg_default()).map_err(e2s)?;
            let gv = gather_grid(&mut cx.comm, &lay, &v).map_err(e2s)?;
            let gf = gather_grid(&mut cx.comm, &lay, &f).map_err(e2s)?;
            let gj = gather_grid(&mut cx.comm, &lay, &jv).map_err(e2s)?;
            let gu = gather_grid(&mut cx.comm, &lay, &u).map_err(e2s)?;
            on_root(cx, || {
                let (Some(v), Some(f), Some(jv), Some(u)) = (&gv, &gf, &gj, &gu) else {
                    return Err("gather".into());
                };
                let mut q = CaseProblem::serial(&sp).map_err(e2s)?;
                let mut fs = vec![0.0; v.len()];
                let Ok(()) = q.residual(v, &mut fs);
                let Ok(()) = q.linearize(v);
                let mut js = vec![0.0; v.len()];
                let Ok(()) = q.apply_jacobian(&fs, &mut js);
                if let (Some(z), Some(zs)) = (&gz, cycle(&q, &fs)?) {
                    let bz = digest(z) == digest(&zs);
                    println!(
                        "  ma {exact:?} {scheme:?} pes {:?}: GMG V-cycle vs serial bitwise {bz}",
                        dec.pes
                    );
                    ensure!(
                        bz || optout,
                        "the 9-point GMG cycle differs from the serial one"
                    );
                }
                let (_, us) =
                    run_with(&mut q, &mut SerialComm, &sp, &gmg_default()).map_err(e2s)?;
                let d = rel_diff(&mut SerialComm, u, &us).map_err(e2s)?;
                let (bf, bj) = (digest(f) == digest(&fs), digest(jv) == digest(&js));
                println!(
                    "  ma {exact:?} {scheme:?} pes {:?}: residual bitwise {bf}, Jacobian bitwise {bj}, solve vs serial rel diff {d:.3e} {}",
                    dec.pes,
                    rep.to_json()
                );
                ensure!(bf && bj, "residual or Jacobian differs from serial");
                // 9-point: tier 2 (1e3 rtol); wide Degenerate: f = 0 on a disc leaves the Jacobian nearly singular
                // there, so the solution differences are about 1e3 times larger (1.9e-8 to 1.8e-7 observed)
                let bound = if scheme == MaScheme::NinePoint {
                    1e-7
                } else {
                    1e-6
                };
                ensure!(
                    d <= bound,
                    "solve: distributed vs serial {d:e} (bound {bound:e})"
                );
                Ok(())
            })?;
            if let Some(f) = &gf {
                cx.digest(
                    &format!(
                        "ma-31-{exact:?}-residual-{}",
                        dec.pes.map(|p| p.to_string()).join("x")
                    ),
                    digest(f),
                );
            }
        }
    }
    Ok(())
}

/// `ma-scale N [RTOL|-] [nine|wide1|wide2]` (not part of `all`; a measurement): the smooth Monge-Ampère case on an
/// `N`-point grid with the 9-point scheme (default; `N = 2^k - 1` coarsens fully) or the wide stencil of width 1 or
/// 2, with Newton's relative tolerance `RTOL` (`-` or absent: the case's default, see `Spec::rtol`; the 9-point
/// default 1e-8 converges up to `N = 4095`, `N = 8191` needs 1e-7) over the balanced decomposition of the PEs,
/// solved by `run_with` with the multigrid options of [`gmg_default`] (`PDE_GMG_OPTOUT=1`: the opt-out). PE 0
/// prints one `MASCALE {...}` line: the PE count, decomposition, scheme, tolerance, set-up-plus-solve wall seconds,
/// the final residual `|F(u)|_2` and the case report (Newton and GMRES iterations, error).
fn ma_scale(cx: &mut Ctx, rest: &[String]) -> R {
    use lamellar_pde::cases::monge_ampere::{CaseProblem, Exact, MaScheme, Spec, run_with};
    use lamellar_solvers::nonlinear::NonlinearProblem;
    let n: u64 = rest
        .first()
        .and_then(|v| v.parse().ok())
        .ok_or("ma-scale N: the grid size")?;
    let scheme = match rest.get(2).map(String::as_str).unwrap_or("nine") {
        "nine" => MaScheme::NinePoint,
        "wide1" => MaScheme::Wide { w: 1 },
        "wide2" => MaScheme::Wide { w: 2 },
        s => return Err(format!("ma-scale: scheme {s}: nine | wide1 | wide2")),
    };
    let mut sp = Spec::new(n, Exact::Smooth, scheme);
    if let Some(t) = rest.get(1).filter(|t| t.as_str() != "-") {
        sp = sp.with_rtol(t.parse().map_err(|_| format!("ma-scale: bad RTOL {t}"))?);
    }
    let g = sp.grid().map_err(e2s)?;
    let dec = BoxDecomp::balanced(&g, cx.np, 1).map_err(e2s)?;
    let optout = std::env::var("PDE_GMG_OPTOUT").is_ok_and(|v| v == "1");
    cx.comm.barrier().map_err(e2s)?;
    let t0 = std::time::Instant::now();
    let mut p = CaseProblem::new(&cx.team, &sp, dec.clone()).map_err(e2s)?;
    let gmg = ma_gmg()?;
    let (rep, u) = run_with(&mut p, &mut cx.comm, &sp, &gmg).map_err(e2s)?;
    cx.comm.barrier().map_err(e2s)?;
    let wall = t0.elapsed().as_secs_f64();
    // the final residual |F(u)|_2 (after the timing)
    let mut f = vec![0.0; u.len()];
    let Ok(()) = p.residual(&u, &mut f);
    let mut ss = [f.iter().map(|v| v * v).sum::<f64>()];
    cx.comm.allreduce_sum(&mut ss).map_err(e2s)?;
    let res = ss[0].sqrt();
    if cx.me == 0 {
        println!(
            "MASCALE {{\"n\":{n},\"np\":{},\"pes\":{:?},\"scheme\":\"{scheme:?}\",\"rtol\":{:e},\"optout\":{optout},\"smoother\":\"{:?}\",\"wall_s\":{wall:.4},\"res_final\":{res:e},\"report\":{}}}",
            cx.np,
            dec.pes,
            sp.rtol,
            gmg.smoother,
            rep.to_json()
        );
    }
    Ok(())
}

// ------------------------------------------------------------------------------------------------ painleve1

/// PAINLEVE1 (`lamellar_pde::cases::painleve1`): (a) the seeded pole trajectory on every PE (serial; the same bits
/// on every PE), and (b) the tritronquee BVP on `[-8i, 8i]`, distributed over slabs of all PEs (FD4, n = 2047 and
/// 1023, continuation in L, Newton-Krylov with GMRES and the per-PE tridiagonal preconditioner), with the real
/// profile and the first real pole from its initial values: every check of the case reports against the mpmath
/// references. With a path ending in `.json`, PE 0 writes the results file of `tools/oracles/painleve1/check.py`.
fn painleve1(cx: &mut Ctx, out: Option<&Path>) -> R {
    use lamellar_pde::cases::painleve1::{
        self as p1, PoleSpec, Tritronquee, TritronqueeOutputs, TritronqueeSpec,
    };
    use lamellar_solvers::comm::broadcast_u64;
    let t0 = Instant::now();
    let data = p1::track(&PoleSpec::default(), 3).map_err(e2s)?;
    let poles_s = t0.elapsed().as_secs_f64();
    let rep_a = p1::pole_report(&data);
    let dg = digest(&data.iter().flat_map(|d| [d.ts, d.h]).collect::<Vec<f64>>());
    let root_dg = broadcast_u64(&mut cx.comm, 0, dg).map_err(e2s)?;
    let local = if root_dg == dg {
        Ok(())
    } else {
        Err(format!(
            "PE {}: the pole trajectory differs from PE 0's",
            cx.me
        ))
    };
    cx.agree(local)?;
    let spec = TritronqueeSpec::default();
    let t1 = Instant::now();
    let mut fine = Tritronquee::new(&cx.team, &spec, GridHaloOpts::default()).map_err(e2s)?;
    let mut coarse = Tritronquee::new(
        &cx.team,
        &spec.clone().with_n((spec.n - 1) / 2),
        GridHaloOpts::default(),
    )
    .map_err(e2s)?;
    let rb = p1::run_tritronquee(&mut fine, &mut coarse, &mut cx.comm, &spec).map_err(e2s)?;
    let bvp_s = t1.elapsed().as_secs_f64();
    let prof = p1::real_profile(rb.fine.y0.re, rb.fine.yp0.re, 1.0 / 4096.0).map_err(e2s)?;
    let pole = p1::tritronquee_first_pole(&PoleSpec::default(), rb.fine.y0.re, rb.fine.yp0.re)
        .map_err(e2s)?;
    let rep_r = p1::real_report(rb.eps, &prof, &pole);
    let db = digest(
        &[rb.fine.y0, rb.fine.yp0]
            .into_iter()
            .chain(rb.fine.imag.iter().map(|x| x.1))
            .collect::<Vec<c64>>(),
    );
    let np = cx.np;
    on_root(cx, || {
        println!("  painleve1 poles ({poles_s:.2}s): {}", rep_a.to_json());
        for d in &data {
            println!(
                "    pole {:+}: t* {:.15} h {:.12} eps {:.1e} steps {} newton {}",
                d.index, d.ts, d.h, d.eps, d.steps, d.newton_iters
            );
        }
        println!(
            "  painleve1 tritronquee np={np} ({bvp_s:.2}s): {}",
            rb.report.to_json()
        );
        println!(
            "    y(0) {:.15} y'(0) {:.15} eps {:.2e}; continuation {} steps ({} rejected), {} Newton, {} GMRES",
            rb.fine.y0.re,
            rb.fine.yp0.re,
            rb.eps,
            rb.fine.steps,
            rb.fine.rejected,
            rb.fine.newton_iters,
            rb.fine.inner_iters
        );
        println!("  painleve1 real axis: {}", rep_r.to_json());
        ensure!(rep_a.passed(), "pole report failed");
        ensure!(rb.report.passed(), "tritronquee report failed");
        ensure!(rep_r.passed(), "real-axis report failed");
        if let Some(path) = out {
            let imp = format!(
                "{{\"name\": \"lamellar-pde cases::painleve1 (RK4 + Newton-Krylov; FD4 BVP, continuation)\", \
                 \"precision\": \"f64\", \"pes\": {np}, \"lamellar_commit\": \"{}\", \"provider\": \"{}\"}}",
                std::env::var("P1_COMMIT").unwrap_or_default(),
                std::env::var("P1_PROVIDER").unwrap_or_default()
            );
            let txt = p1::oracle_results(
                &imp,
                &data,
                Some(&TritronqueeOutputs::new(&rb, &prof, &pole)),
            );
            std::fs::write(path, txt).map_err(e2s)?;
            println!("  painleve1: wrote {}", path.display());
        }
        Ok(())
    })?;
    cx.digest("painleve1-poles", dg);
    cx.digest("painleve1-bvp", db);
    Ok(())
}

// ------------------------------------------------------------------------------------------------ halo failure

/// A neighbour-flag timeout reaches every PE: the last PE starts its first exchange late (1.5 s against a 0.3 s
/// flag timeout), so its neighbours time out; they publish the poison value, and every PE's exchange fails within
/// `np + 1` exchanges (one neighbour hop per exchange), the last PE with "a neighbour PE failed". No PE hangs and
/// none returns Ok from an exchange after a neighbour failed. (Through a grid operator the same failure aborts the
/// team; this calls the halo directly to observe the errors.)
fn halo_fail(cx: &mut Ctx) -> R {
    if cx.np < 2 {
        if cx.me == 0 {
            println!("  halo-fail: needs 2 PEs, skipped");
        }
        return Ok(());
    }
    let g = Grid::<3>::cube(8, 0.0, 1.0, Boundary::Periodic).map_err(e2s)?;
    let dec = BoxDecomp::balanced(&g, cx.np, 1).map_err(e2s)?;
    let lay = GridLayout::new(&g, &dec, cx.me).map_err(e2s)?;
    let mut opts = GridHaloOpts::default().with_sync(HaloSync::NeighbourFlag);
    opts.flag_timeout_s = 0.3;
    let mut halo =
        GridHalo::<c64, 3>::new(&cx.team, &lay, 1, Reach::Faces, 1, opts).map_err(e2s)?;
    let x = seeded(&lay, 3);
    let last = cx.np - 1;
    if cx.me == last {
        std::thread::sleep(std::time::Duration::from_millis(1500));
    }
    let mut failed = None;
    for e in 0..cx.np + 1 {
        if let Err(err) = halo.exchange(&x, || (), |_| ()) {
            failed = Some((e, err.to_string()));
            break;
        }
    }
    let local = match &failed {
        None => Err(format!("PE {}: every exchange succeeded", cx.me)),
        Some((_, m)) if cx.me == last && !m.contains("neighbour PE failed") => {
            Err(format!("PE {last}: expected a failed neighbour, got {m}"))
        }
        Some((_, m)) if !m.contains("timed out") && !m.contains("neighbour PE failed") => {
            Err(format!("PE {}: unexpected {m}", cx.me))
        }
        Some(_) => Ok(()),
    };
    cx.agree(local)?;
    drop(halo);
    if cx.me == 0 {
        println!(
            "  halo-fail: a late PE {last} (flag timeout 0.3 s): every PE's exchange failed (PE 0 at exchange {:?})",
            failed.map(|f| f.0)
        );
    }
    Ok(())
}

// ------------------------------------------------------------------------------------------------ agreement

/// Local failures on one PE only reach every PE: `Schrodinger::new` with a non-finite potential value owned by the
/// last PE, and `Jacobi::new_agreed` on an operator whose diagonal is zero on the last PE only. Every PE returns an
/// error (the failing PE its own, the others `Remote`) and the harness goes on (no PE is left in a collective).
fn agree(cx: &mut Ctx) -> R {
    let sp = tdse_spec();
    let g = sp.grid().map_err(e2s)?;
    let dec = BoxDecomp::balanced(&g, cx.np, 1).map_err(e2s)?;
    let last = cx.np - 1;
    // a point owned by the last PE: the high corner of the grid
    let lay = GridLayout::new(&g, &dec, last).map_err(e2s)?;
    let b = lay.local_box();
    // within half a spacing of the last PE's high corner point: that point only
    let corner: [f64; 3] = std::array::from_fn(|d| g.coord(d, b.hi[d] as i64 - 1) - 0.5 * g.h(d));
    let pot = sp.potential();
    let bad = move |x: [f64; 3]| {
        if (0..3).all(|d| x[d] > corner[d]) {
            f64::NAN
        } else {
            pot(x)
        }
    };
    let r = Schrodinger::new(
        &cx.team,
        g.clone(),
        dec.clone(),
        sp.order,
        bad,
        GridHaloOpts::default(),
    );
    let want =
        |me: usize, e: &SolverError<std::convert::Infallible, lamellar_pde::error::PdeFailure>| {
            if me == last {
                matches!(e, SolverError::InvalidInput(_))
            } else {
                matches!(e, SolverError::Remote)
            }
        };
    let local = match &r {
        Ok(_) => Err("Schrodinger::new accepted a non-finite potential".to_string()),
        Err(e) if want(cx.me, e) || (cx.np == 1 && matches!(e, SolverError::InvalidInput(_))) => {
            Ok(())
        }
        Err(e) => Err(format!("Schrodinger::new: unexpected {e:?}")),
    };
    drop(r);
    cx.agree(local)?;
    // Jacobi on a diagonal that is zero at one point of the last PE only
    struct ZeroDiag<'a> {
        h: &'a Schrodinger<3>,
        zero: bool,
    }
    impl DistOperator for ZeroDiag<'_> {
        fn global_len(&self) -> u64 {
            self.h.global_len()
        }
        fn local_range(&self) -> std::ops::Range<u64> {
            self.h.local_range()
        }
    }
    impl LinearOperator<c64> for ZeroDiag<'_> {
        type Error = std::convert::Infallible;
        fn apply(&mut self, x: &[c64], y: &mut [c64]) -> Result<(), Self::Error> {
            y.copy_from_slice(x);
            Ok(())
        }
        fn diagonal(&self, d: &mut [c64]) -> Option<()> {
            d.iter_mut().for_each(|v| *v = c64::new(1.0, 0.0));
            if self.zero && !d.is_empty() {
                d[0] = c64::new(0.0, 0.0);
            }
            Some(())
        }
    }
    let h = Schrodinger::new(
        &cx.team,
        g.clone(),
        dec.clone(),
        sp.order,
        sp.potential(),
        GridHaloOpts::default(),
    )
    .map_err(e2s)?;
    let op = ZeroDiag {
        h: &h,
        zero: cx.me == last,
    };
    let r = Jacobi::new_agreed(&mut cx.comm, &op);
    let local = match &r {
        Ok(_) => Err("Jacobi::new_agreed accepted a zero diagonal".to_string()),
        Err(SolverError::InvalidInput(_)) if cx.me == last => Ok(()),
        Err(SolverError::Remote) if cx.me != last => Ok(()),
        Err(e) => Err(format!("Jacobi::new_agreed: unexpected {e:?}")),
    };
    cx.agree(local)?;
    // a Variable stencil built for PE 0's box on the last PE only (np > 1): refused there, Remote elsewhere
    if cx.np > 1 {
        let offs = vec![[0i8, 0, 0], [1, 0, 0], [-1, 0, 0]];
        let me_lay = GridLayout::new(&g, &dec, cx.me).map_err(e2s)?;
        let lay0 = GridLayout::new(&g, &dec, 0).map_err(e2s)?;
        let var = lamellar_pde::stencil::Variable::<c64, 3>::new(
            if cx.me == last { &lay0 } else { &me_lay },
            offs,
            |_, t| c64::new(t as f64, 0.0),
        );
        let r = StencilOperator::new(
            &cx.team,
            g.clone(),
            dec.clone(),
            var,
            Homogeneous,
            GridHaloOpts::default(),
        );
        let local = match &r {
            Ok(_) => Err("a Variable of another box was accepted".to_string()),
            Err(e) if want(cx.me, e) => Ok(()),
            Err(e) => Err(format!("Variable: unexpected {e:?}")),
        };
        drop(r);
        cx.agree(local)?;
    }
    if cx.me == 0 {
        println!(
            "  agree: a bad potential / diagonal / Variable box on PE {last} only: every PE got an error (PE {last} its own, the others Remote)"
        );
    }
    Ok(())
}

fn run(cx: &mut Ctx, cmd: &str, rest: &[String]) -> R {
    let dir = rest
        .first()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("pde-dist"));
    match cmd {
        "stencil" => stencil(cx),
        "solvers" => solvers(cx),
        "tdse" => tdse(cx),
        "ckpt" => ckpt(cx, &dir),
        "agree" => agree(cx),
        "wave" => wave(cx),
        "halo-fail" => halo_fail(cx),
        "mg" => mg(cx),
        "mg-agg" => mg_agg(cx),
        "ma" => ma(cx),
        "ma-tab" => ma_tab::run(cx, rest),
        "ma-scale" => ma_scale(cx, rest),
        "restart" => restart(cx, &dir, rest.get(1).map(String::as_str).unwrap_or("")),
        "painleve1" => painleve1(
            cx,
            rest.first().filter(|p| p.ends_with(".json")).map(Path::new),
        ),
        _ => Err(format!("unknown subcommand {cmd}")),
    }
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).take_while(|a| a != "--").collect();
    let world: LamellarWorld = lamellar::LamellarWorldBuilder::new().build();
    let team = world.team();
    let (me, np) = (world.my_pe(), world.num_pes());
    let comm = match TeamComm::new(&team) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("PE {me}: TeamComm: {e}");
            std::process::exit(2);
        }
    };
    let mut cx = Ctx { team, comm, me, np };
    {
        // the kernels of the Krylov propagator and GMRES (the default options; `LAMELLAR_SOLVERS_SIMD` overrides),
        // checked to agree on every PE, so that every DIGEST line has its configuration
        let kv = lamellar_solvers::krylov::KrylovOpts::new(30, 1e-10).kernel_variant();
        let gv = lamellar_solvers::linear::LinearOpts::default().gmres_kernel_variant();
        let code = |v: lamellar_solvers::outcome::KernelVariant| {
            ["off", "lanes", "lanes-fma", "avx2", "avx2-fma"]
                .iter()
                .position(|n| *n == v.as_str())
                .unwrap_or(9) as u64
        };
        let agreed =
            lamellar_solvers::comm::check_agreement(&mut cx.comm, &[code(kv) * 16 + code(gv)])
                .is_ok();
        if me == 0 {
            println!("CONFIG kernels krylov={kv} gmres={gv} agreed={agreed}");
        }
    }
    let (cmds, rest): (Vec<String>, Vec<String>) = match args.first().map(String::as_str) {
        None | Some("all") => (
            [
                "stencil",
                "solvers",
                "tdse",
                "ckpt",
                "agree",
                "wave",
                "halo-fail",
                "mg",
                "ma",
                "painleve1",
            ]
            .map(String::from)
            .to_vec(),
            args.get(1).cloned().into_iter().collect(),
        ),
        Some(c) => (vec![c.to_string()], args[1..].to_vec()),
    };
    let mut failed = false;
    for c in &cmds {
        let t0 = Instant::now();
        let r = run(&mut cx, c, &rest);
        if let Err(e) = &r {
            eprintln!("PE {me}: {c}: {e}");
        }
        let any = any_failed(&mut cx.comm, r.is_err()).unwrap_or(true);
        if me == 0 {
            println!(
                "{} {c} np={np} ({:.2}s)",
                if any { "FAIL" } else { "PASS" },
                t0.elapsed().as_secs_f64()
            );
        }
        failed |= any;
    }
    drop(cx);
    drop(world);
    if failed {
        std::process::exit(1);
    }
}
