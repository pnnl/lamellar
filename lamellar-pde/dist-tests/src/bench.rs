//! `pde_bench`: benchmark case 1 (the time-dependent Schrödinger equation, harmonic trap, coherent state) on a
//! cube grid, Lanczos propagation. Prints one JSON record per run on PE 0 (`BENCH {...}`), with the accuracy check
//! against the exact solution, so a timing never comes from a wrong answer. A skeleton: one case, one propagator.
//!
//! ```text
//! pde_bench [N [ORDER(2|4) [STEPS_OUT]]] -- <launcher options>
//! ```

#![allow(clippy::neg_cmp_op_on_partial_ord, clippy::manual_div_ceil)]

use lamellar::LamellarWorld;
use lamellar_pde::c64;
use lamellar_pde::cases::tdse_harmonic::{Spec, fill_exact, spatial_bound};
use lamellar_pde::disc::Schrodinger;
use lamellar_pde::grid::BoxDecomp;
use lamellar_pde::halo::GridHaloOpts;
use lamellar_pde::report::{CaseReport, rel_diff};
use lamellar_pde::stencil::FdOrder;
use lamellar_solvers::comm::TeamComm;
use lamellar_solvers::krylov::{self, KrylovOpts};
use lamellar_solvers::layout::DistOperator;
use std::time::Instant;

fn run(world: &LamellarWorld, n: u64, order: FdOrder, n_out: usize) -> Result<CaseReport, String> {
    let e2s = |e: &dyn std::fmt::Display| e.to_string();
    let team = world.team();
    let np = world.num_pes();
    let mut comm = TeamComm::new(&team).map_err(|e| e2s(&e))?;
    let sp = Spec::<3>::new(n, 12.0, 1.0, [1.0, 0.5, 0.0], order)
        .with_times(std::f64::consts::FRAC_PI_2, n_out);
    sp.validate().map_err(|e| e2s(&e))?;
    let g = sp.grid().map_err(|e| e2s(&e))?;
    let dec = BoxDecomp::balanced(&g, np, 2).map_err(|e| e2s(&e))?;
    let mut h = Schrodinger::new(
        &team,
        g,
        dec.clone(),
        order,
        sp.potential(),
        GridHaloOpts::default(),
    )
    .map_err(|e| e2s(&e))?;
    let lay = h.layout().clone();
    let mut psi = vec![c64::new(0.0, 0.0); lay.local_len()];
    fill_exact(&lay, &sp, 0.0, &mut psi).map_err(|e| e2s(&e))?;
    let t0 = Instant::now();
    let o = krylov::evolve(
        &mut h,
        &mut comm,
        &mut psi,
        &sp.times(),
        &KrylovOpts::new(sp.m, sp.tol),
        |_, _, _, _| Ok(()),
    )
    .map_err(|e| e2s(&e))?;
    let wall = t0.elapsed().as_secs_f64();
    let hs = h.halo_stats().cloned().unwrap_or_default();
    let mut ex = vec![c64::new(0.0, 0.0); psi.len()];
    fill_exact(&lay, &sp, sp.t_end, &mut ex).map_err(|e| e2s(&e))?;
    let err = rel_diff(&mut comm, &psi, &ex).map_err(|e| e2s(&e))?;
    let bound =
        spatial_bound(&mut h, &mut comm, &lay, &sp, sp.t_end, 9).map_err(|e| e2s(&e))? + 1e-11;
    let c = &o.stats.counts;
    let mut r = CaseReport::new("tdse_harmonic_lanczos");
    r.value("n", n as f64)
        .value("order", if order == FdOrder::Fd2 { 2.0 } else { 4.0 })
        .value("pes", np as f64)
        .value("pes_x", dec.pes[0] as f64)
        .value("pes_y", dec.pes[1] as f64)
        .value("pes_z", dec.pes[2] as f64)
        .value(
            "threads",
            std::env::var("LAMELLAR_THREADS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0.0),
        )
        .value("wall_s", wall)
        .value("matvecs", c.matvecs as f64)
        .value("steps", c.steps.len() as f64)
        .value("s_per_matvec", wall / c.matvecs.max(1) as f64)
        .value("t_matvec", o.stats.timings.matvec)
        .value("t_orth", o.stats.timings.orth)
        .value("t_allreduce", o.stats.timings.allreduce)
        .value("halo_exchanges", hs.exchanges as f64)
        .value("halo_bytes_pe0", hs.bytes_fetched as f64)
        .value("halo_t_sync", hs.t_sync)
        .value("halo_t_wait", hs.t_wait)
        .check(
            "err_vs_exact",
            err,
            bound,
            "relative grid error at t_end below t max|tau| + steps * tol",
        )
        .check(
            "norm_drift",
            c.max_norm_drift / c.norm0.unwrap_or(1.0),
            1e-12,
            "unitary propagation: rounding only",
        );
    Ok(r)
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).take_while(|a| a != "--").collect();
    let n = args.first().and_then(|s| s.parse().ok()).unwrap_or(48u64);
    let order = if args.get(1).map(String::as_str) == Some("4") {
        FdOrder::Fd4
    } else {
        FdOrder::Fd2
    };
    let n_out = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(2usize);
    let world = lamellar::LamellarWorldBuilder::new().build();
    let me = world.my_pe();
    let code = match run(&world, n, order, n_out) {
        Ok(r) => {
            if me == 0 {
                println!("BENCH {}", r.to_json());
            }
            i32::from(!r.passed())
        }
        Err(e) => {
            eprintln!("PE {me}: {e}");
            1
        }
    };
    drop(world);
    if code != 0 {
        std::process::exit(code);
    }
}
