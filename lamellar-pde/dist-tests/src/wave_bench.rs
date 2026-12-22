//! `wave_bench`: benchmark case 4 (the wave equation, leapfrog, FD2, homogeneous Dirichlet) on an `N^3` cube.
//! For each halo synchronization (team barrier, neighbour flags) it runs `S` and `2 S` steps without the energy
//! monitor and counts the solvers' collective calls (all-reduces and barriers through the `Comm`): the counts must be
//! equal (**no reduction per step**). Prints one JSON record per run on PE 0 (`BENCH {...}`), with the case's
//! accuracy checks (error against the standing wave, energy at the end), so a timing never comes from a wrong
//! answer.
//!
//! ```text
//! wave_bench [N [S]] -- <launcher options>
//! ```

#![allow(clippy::manual_div_ceil)]

use lamellar::LamellarWorld;
use lamellar_pde::cases::wave_box::{Spec, Wave, run};
use lamellar_pde::grid::BoxDecomp;
use lamellar_pde::halo::{GridHaloOpts, HaloSync};
use lamellar_pde::report::CaseReport;
use lamellar_pde::stencil::FdOrder;
use lamellar_solvers::comm::{Comm, CommError, ReduceOp, TeamComm};
use std::time::Instant;

/// A communicator that counts the collective calls of the one it wraps.
struct Counting<C> {
    inner: C,
    calls: u64,
}
impl<C: Comm> Comm for Counting<C> {
    fn rank(&self) -> usize {
        self.inner.rank()
    }
    fn size(&self) -> usize {
        self.inner.size()
    }
    fn allreduce_sum(&mut self, b: &mut [f64]) -> Result<(), CommError> {
        self.calls += 1;
        self.inner.allreduce_sum(b)
    }
    fn barrier(&mut self) -> Result<(), CommError> {
        self.calls += 1;
        self.inner.barrier()
    }
    fn allreduce_u64(&mut self, b: &mut [u64], op: ReduceOp) -> Result<(), CommError> {
        self.calls += 1;
        self.inner.allreduce_u64(b, op)
    }
}

fn one(
    world: &LamellarWorld,
    n: u64,
    steps: u64,
    sync: HaloSync,
) -> Result<(CaseReport, u64), String> {
    let e2s = |e: &dyn std::fmt::Display| e.to_string();
    let team = world.team();
    let np = world.num_pes();
    let mut comm = Counting {
        inner: TeamComm::new(&team).map_err(|e| e2s(&e))?,
        calls: 0,
    };
    let base = Spec::<3>::new(n, [1, 1, 2], FdOrder::Fd2).with_monitor(false);
    let sp = base.clone().with_t_end(steps as f64 * base.dt);
    let g = sp.grid().map_err(|e| e2s(&e))?;
    let dec = BoxDecomp::balanced(&g, np, 1).map_err(|e| e2s(&e))?;
    let mut w = Wave::new(
        &team,
        &sp,
        dec.clone(),
        GridHaloOpts::default().with_sync(sync),
    )
    .map_err(|e| e2s(&e))?;
    comm.barrier().map_err(|e| e2s(&e))?;
    let before = comm.calls;
    let t0 = Instant::now();
    let (mut r, _) = run(&mut w, &mut comm, &sp).map_err(|e| e2s(&e))?;
    let wall = t0.elapsed().as_secs_f64();
    let calls = comm.calls - before;
    let hs = w.halo_stats().cloned().unwrap_or_default();
    r.value("n", n as f64)
        .value("pes", np as f64)
        .value("pes_x", dec.pes[0] as f64)
        .value("pes_y", dec.pes[1] as f64)
        .value("pes_z", dec.pes[2] as f64)
        .value(
            "sync_neighbour_flag",
            if sync == HaloSync::NeighbourFlag {
                1.0
            } else {
                0.0
            },
        )
        .value("collectives", calls as f64)
        .value("wall_s", wall)
        .value("s_per_step", wall / steps as f64)
        .value("halo_exchanges", hs.exchanges as f64)
        .value("halo_t_sync", hs.t_sync)
        .value("halo_t_wait", hs.t_wait);
    Ok((r, calls))
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).take_while(|a| a != "--").collect();
    let n = args.first().and_then(|s| s.parse().ok()).unwrap_or(64u64);
    let s = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(50u64);
    let world = lamellar::LamellarWorldBuilder::new().build();
    let me = world.my_pe();
    let mut ok = true;
    for sync in [HaloSync::TeamBarrier, HaloSync::NeighbourFlag] {
        let mut counts = Vec::new();
        for steps in [s, 2 * s] {
            match one(&world, n, steps, sync) {
                Ok((r, calls)) => {
                    if me == 0 {
                        println!("BENCH {}", r.to_json());
                    }
                    ok &= r.passed();
                    counts.push(calls);
                }
                Err(e) => {
                    eprintln!("PE {me}: {e}");
                    ok = false;
                }
            }
        }
        if counts.len() == 2 && counts[0] != counts[1] {
            ok = false;
        }
        if me == 0 {
            println!(
                "{} wave_bench {sync:?}: collectives {counts:?} for {s} and {} steps",
                if counts.len() == 2 && counts[0] == counts[1] {
                    "PASS"
                } else {
                    "FAIL"
                },
                2 * s
            );
        }
    }
    drop(world);
    if !ok {
        std::process::exit(1);
    }
}
