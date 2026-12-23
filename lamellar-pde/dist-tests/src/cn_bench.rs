//! `cn_bench`: the Crank-Nicolson matvec chain of case 1 (the Schrödinger operator on a cube grid inside the CN
//! system `I - θ dt (-i H)`), for A/B timing of the matvec and a bitwise check of the results. Prints one line on
//! PE 0:
//!
//! ```text
//! CNBENCH {"n":..,"pes":..,"reps":..,"matvec_s":..,"matvec_min_s":..,"cn_s":..,"steps":..,"inner_iters":..,
//!          "digest_mv":"..","digest_cn":".."}
//! ```
//!
//! `matvec_s` is the mean seconds of one application of the CN system over `REPS` applications (after one warm-up),
//! `matvec_min_s` the fastest batch of 10; `digest_mv` the digest of the gathered result of the last application,
//! `digest_cn` that of the state after `STEPS` CN steps (COCG, Jacobi): both must not change with a refactoring
//! that keeps the per-element expressions.
//!
//! ```text
//! cn_bench [N [REPS [STEPS]]] -- <launcher options>
//! ```

// The expansion of `#[lamellar::main]` (runtime code) trips `manual_div_ceil`.
#![allow(clippy::manual_div_ceil)]

use lamellar::LamellarWorld;
use lamellar_pde::cases::tdse_harmonic::{Spec, fill_exact};
use lamellar_pde::disc::Schrodinger;
use lamellar_pde::grid::{BoxDecomp, gather_grid};
use lamellar_pde::halo::GridHaloOpts;
use lamellar_pde::stencil::FdOrder;
use lamellar_pde::{Scalar, c64};
use lamellar_solvers::comm::{Comm, TeamComm};
use lamellar_solvers::linear::{Jacobi, LinearOperator, LinearOpts};
use lamellar_solvers::seed;
use lamellar_solvers::time::{Integrator, TimeOpts, UnitaryProblem};
use std::time::Instant;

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

fn run(world: &LamellarWorld, n: u64, reps: usize, steps: u64) -> Result<String, String> {
    let e2s = |e: &dyn std::fmt::Debug| format!("{e:?}");
    let team = world.team();
    let np = world.num_pes();
    let mut comm = TeamComm::new(&team).map_err(|e| e2s(&e))?;
    let sp = Spec::<3>::new(n, 12.0, 1.0, [1.0, 0.5, 0.0], FdOrder::Fd2);
    sp.validate().map_err(|e| e2s(&e))?;
    let g = sp.grid().map_err(|e| e2s(&e))?;
    let dec = BoxDecomp::balanced(&g, np, 1).map_err(|e| e2s(&e))?;
    let h = Schrodinger::new(
        &team,
        g,
        dec,
        FdOrder::Fd2,
        sp.potential(),
        GridHaloOpts::default(),
    )
    .map_err(|e| e2s(&e))?;
    let lay = h.layout().clone();
    let nl = lay.local_len();
    let mut psi = vec![c64::new(0.0, 0.0); nl];
    fill_exact(&lay, &sp, 0.0, &mut psi).map_err(|e| e2s(&e))?;
    let dt = sp.t_end / 400.0;
    let opts = TimeOpts::crank_nicolson(dt).with_inner(LinearOpts::new(1e-12, 300));
    let mut prob = UnitaryProblem::new(h);
    let mut integ = Integrator::<c64>::new(opts, nl).map_err(|e| e2s(&e))?;
    // the matvec chain: the CN system applied to psi, `reps` times (y from x, x unchanged)
    let mut y = vec![c64::new(0.0, 0.0); nl];
    let (mut total, mut best) = (0.0f64, f64::INFINITY);
    {
        let mut sys = integ.theta_system(prob.generator());
        let _ = sys.apply(&psi, &mut y);
        let mut done = 0;
        while done < reps {
            let k = 10.min(reps - done);
            comm.barrier().map_err(|e| e2s(&e))?;
            let t0 = Instant::now();
            for _ in 0..k {
                let _ = sys.apply(&psi, &mut y);
            }
            comm.barrier().map_err(|e| e2s(&e))?;
            let s = t0.elapsed().as_secs_f64();
            total += s;
            best = best.min(s / k as f64);
            done += k;
        }
    }
    let dmv = gather_grid(&mut comm, &lay, &y)
        .map_err(|e| e2s(&e))?
        .map(|v| digest(&v))
        .unwrap_or(0);
    let mut m = Jacobi::new_agreed(&mut comm, &integ.theta_system(prob.generator()))
        .map_err(|e| e2s(&e))?;
    let times = [steps as f64 * dt];
    let t0 = Instant::now();
    let o = integ
        .run(
            &mut prob,
            &mut m,
            &mut comm,
            &mut psi,
            &times,
            |_, _, _, _| Ok(()),
        )
        .map_err(|e| e2s(&e))?;
    let cn_s = t0.elapsed().as_secs_f64();
    let dcn = gather_grid(&mut comm, &lay, &psi)
        .map_err(|e| e2s(&e))?
        .map(|v| digest(&v))
        .unwrap_or(0);
    let c = &o.stats.counts;
    Ok(format!(
        "{{\"n\":{n},\"pes\":{np},\"reps\":{reps},\"matvec_s\":{:.6e},\"matvec_min_s\":{best:.6e},\"cn_s\":{cn_s:.4},\"steps\":{},\"inner_iters\":{},\"digest_mv\":\"{dmv:016x}\",\"digest_cn\":\"{dcn:016x}\"}}",
        total / reps.max(1) as f64,
        c.steps,
        c.inner_iters
    ))
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).take_while(|a| a != "--").collect();
    let n = args.first().and_then(|s| s.parse().ok()).unwrap_or(64u64);
    let reps = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(50usize);
    let steps = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(4u64);
    let world = lamellar::LamellarWorldBuilder::new().build();
    let me = world.my_pe();
    let code = match run(&world, n, reps, steps) {
        Ok(line) => {
            if me == 0 {
                println!("CNBENCH {line}");
            }
            0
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
