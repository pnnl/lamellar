//! `poisson_smoke`: `-Δ_h u = f` on the unit cube, homogeneous Dirichlet, FD2, CG + Jacobi, with `f = -Δ_h u*` for a
//! seeded `u*`: the error must be below `kappa * rtol`. A smoke driver for the linear path (phase 1b builds the
//! elliptic cases on it).
//!
//! ```text
//! poisson_smoke [N] -- <launcher options>
//! ```

#![allow(clippy::neg_cmp_op_on_partial_ord, clippy::manual_div_ceil)]

use lamellar_pde::bc::Homogeneous;
use lamellar_pde::grid::{Boundary, BoxDecomp, Grid, field};
use lamellar_pde::halo::GridHaloOpts;
use lamellar_pde::report::{CaseReport, rel_diff};
use lamellar_pde::stencil::{Laplacian, StencilOperator};
use lamellar_solvers::comm::TeamComm;
use lamellar_solvers::layout::DistOperator;
use lamellar_solvers::linear::{Jacobi, LinearOperator, LinearOpts, Shifted, cg};
use lamellar_solvers::seed;
use std::time::Instant;

fn run(world: &lamellar::LamellarWorld, n: u64) -> Result<CaseReport, String> {
    let s = |e: &dyn std::fmt::Display| e.to_string();
    let team = world.team();
    let mut comm = TeamComm::new(&team).map_err(|e| s(&e))?;
    let g = Grid::<3>::cube(n, 0.0, 1.0, Boundary::Dirichlet).map_err(|e| s(&e))?;
    let dec = BoxDecomp::balanced(&g, world.num_pes(), 1).map_err(|e| s(&e))?;
    let lap = StencilOperator::<f64, _, _, 3>::new(
        &team,
        g.clone(),
        dec,
        Laplacian::fd2(&g),
        Homogeneous,
        GridHaloOpts::default(),
    )
    .map_err(|e| s(&e))?;
    let lay = lap.layout().clone();
    let mut a = Shifted::new(lap, -1.0, 0.0);
    let mut us = vec![0.0f64; lay.local_len()];
    field::fill_indexed(&lay, &mut us, |k, _| seed::uniform(9, 0, k) - 0.5).map_err(|e| s(&e))?;
    let mut f = vec![0.0; us.len()];
    a.apply(&us, &mut f).map_err(|e| s(&e))?;
    // kappa(-Δ_h) <= (4 D / h^2) / (D pi^2 / 1.2): the discrete smallest eigenvalue is within 20% of the continuous
    let kappa = (4.0 / (g.h(0) * g.h(0))) / (std::f64::consts::PI.powi(2) / 1.2);
    let rtol = 1e-10;
    let mut m = Jacobi::new(&a).map_err(|e| s(&e))?;
    let mut x = vec![0.0; us.len()];
    let t0 = Instant::now();
    let o = cg(
        &mut a,
        &mut m,
        &mut comm,
        &f,
        &mut x,
        &LinearOpts::new(rtol, 20 * n),
    )
    .map_err(|e| s(&e))?;
    let wall = t0.elapsed().as_secs_f64();
    let err = rel_diff(&mut comm, &x, &us).map_err(|e| s(&e))?;
    let mut r = CaseReport::new("poisson_smoke_cg_jacobi");
    r.value("n", n as f64)
        .value("pes", world.num_pes() as f64)
        .value("iters", o.result.iters as f64)
        .value("wall_s", wall)
        .check(
            "err_vs_exact",
            err,
            kappa * rtol,
            "CG stops at |r|/|b| <= rtol, so |e|/|u| <= kappa rtol",
        );
    Ok(r)
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).take_while(|a| a != "--").collect();
    let n = args.first().and_then(|v| v.parse().ok()).unwrap_or(32u64);
    let world = lamellar::LamellarWorldBuilder::new().build();
    let me = world.my_pe();
    let code = match run(&world, n) {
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
