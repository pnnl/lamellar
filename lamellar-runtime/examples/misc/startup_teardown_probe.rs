/// ------------Lamellar probe: world start-up and teardown time -------------------
/// Times `LamellarWorldBuilder::build()` (PMI exchange, endpoint set-up and warm-up, the UCC bootstrap) and the drop of
/// the world (final barriers, collective and endpoint teardown), with a barrier and one put to every other PE between
/// them so every connection is in use. Prints one line per PE:
///   `STP pe=<p> n=<N> build_s=<s> work_s=<s> teardown_s=<s> t_done=<epoch s>`
/// `t_done` is the wall clock after the drop returned; a job script can subtract it from the process end time to get
/// the time the process takes to exit.
///
/// Environment variables:
///   STP_LOG  if set, a `tracing` filter (e.g. `drop=debug`): the backends then log their teardown phases
/// --------------------------------------------------------------------
use lamellar::memregion::prelude::*;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[lamellar::main]
fn main() {
    if let Ok(filter) = std::env::var("STP_LOG") {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
            .with_writer(std::io::stderr)
            .try_init();
    }
    let t = Instant::now();
    let world = lamellar::LamellarWorldBuilder::new().build();
    let build_s = t.elapsed().as_secs_f64();
    let my_pe = world.my_pe();
    let n = world.num_pes();

    let t = Instant::now();
    world.barrier();
    let region = world.alloc_shared_mem_region::<u64>(n).block();
    world.barrier();
    for i in 1..n {
        // SAFETY: each PE writes only its own slot (`my_pe`) on every target, and nobody reads the region.
        unsafe { region.put_blocking((my_pe + i) % n, my_pe, my_pe as u64) };
    }
    world.barrier();
    drop(region);
    let work_s = t.elapsed().as_secs_f64();

    let t = Instant::now();
    drop(world);
    let teardown_s = t.elapsed().as_secs_f64();
    let t_done = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    println!(
        "STP pe={my_pe} n={n} build_s={build_s:.3} work_s={work_s:.3} teardown_s={teardown_s:.3} t_done={t_done:.3}"
    );
}
