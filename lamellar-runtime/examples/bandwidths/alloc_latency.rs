/// Latency of the collective memory allocations and registrations: `alloc_shared_mem_region` (which makes two
/// backend registrations and two key exchanges: the collective sync area and the data) at a small and a large size, and
/// `try_register_external_shared_mem_region` of a static buffer.
///
/// Each iteration times the call alone; the region is then dropped and the PEs synchronise (not timed). PE 0 prints one
/// line per case with the mean, median, minimum and maximum of its times over the iterations (`ALLOC_LAT_ITERS`, default
/// 200, at most 240 for the external case, after 10 warm-up iterations). Each external iteration registers a different
/// page, since a dropped region's range is released asynchronously.
use lamellar::active_messaging::prelude::*;
use lamellar::memregion::prelude::*;
use std::time::Instant;

#[repr(align(4096))]
#[derive(Clone, Copy)]
struct Page {
    _words: [u8; EXT_LEN],
}
const EXT_LEN: usize = 4096;
const EXT_PAGES: usize = 250;
static mut EXT: [Page; EXT_PAGES] = [Page {
    _words: [0; EXT_LEN],
}; EXT_PAGES];

fn report(world: &LamellarWorld, case: &str, mut times_us: Vec<f64>) {
    if world.my_pe() == 0 {
        let n = times_us.len();
        times_us.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let mean = times_us.iter().sum::<f64>() / n as f64;
        println!(
            "ALLOC_LAT case={case} pes={} iters={n} mean_us={mean:.1} p50_us={:.1} min_us={:.1} max_us={:.1}",
            world.num_pes(),
            times_us[n / 2],
            times_us[0],
            times_us[n - 1]
        );
    }
    world.barrier();
}

#[lamellar::main]
fn main() {
    let world = lamellar::LamellarWorldBuilder::new().build();
    let iters: usize = std::env::var("ALLOC_LAT_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(200);
    const WARMUP: usize = 10;

    for (case, bytes) in [("shared-4KiB", 4096usize), ("shared-1MiB", 1 << 20)] {
        let mut times = Vec::with_capacity(iters);
        for i in 0..WARMUP + iters {
            let t0 = Instant::now();
            let region = world.alloc_shared_mem_region::<u8>(bytes).block();
            let dt = t0.elapsed().as_secs_f64() * 1e6;
            drop(region);
            world.barrier();
            if i >= WARMUP {
                times.push(dt);
            }
        }
        report(&world, case, times);
    }

    let base = (&raw mut EXT).cast::<u8>();
    let ext_iters = iters.min(EXT_PAGES - WARMUP);
    let mut times = Vec::with_capacity(ext_iters);
    for i in 0..WARMUP + ext_iters {
        // SAFETY: page `i` is inside `EXT` (`i < EXT_PAGES`).
        let ptr = unsafe { base.add(i * EXT_LEN) };
        let t0 = Instant::now();
        // SAFETY: `EXT` lives for the whole program and each page is only reached through its region.
        let region = unsafe { world.try_register_external_shared_mem_region::<u8>(ptr, EXT_LEN) }
            .block()
            .expect("external registration failed");
        let dt = t0.elapsed().as_secs_f64() * 1e6;
        drop(region);
        world.barrier();
        if i >= WARMUP {
            times.push(dt);
        }
    }
    report(&world, "external-4KiB", times);
}
