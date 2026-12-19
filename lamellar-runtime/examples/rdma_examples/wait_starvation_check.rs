/// ------------Lamellar Example: a blocking wait while other threads keep issuing (T-23 c) -------------
/// PE 0 starts `ISSUERS` plain threads (default 3) that issue small `put_unmanaged`s to PE 1 without pause, and then,
/// on the main thread, times `WAITS` (default 20) blocking puts (`put_blocking`) to PE 1. On the libfabric backend a
/// blocking put waits on the shared put counter, so it waits for the other threads' puts too. A wait that could only
/// finish once the issued count stopped moving would never finish while the issuers run: a watchdog thread stops them
/// after `CAP_S` seconds (default 20) so the example still ends, and it then reports the starved wait.
///
/// Prints `wait_starvation_check PE 0: <done>/<waits> waits, max <ms> ms, median <ms> ms, <n> puts by <k> issuers,
/// starved=<bool>: PASS|FAIL` and exits with status 1 on FAIL (a starved wait, or a wait over `MAX_WAIT_MS`, default
/// 2000). Needs at least 2 PEs; PEs other than 0 only take part in the barriers.
///
/// Usage: wait_starvation_check [ISSUERS] [WAITS] [CAP_S] [MAX_WAIT_MS]
///----------------------------------------------------------------
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use lamellar::memregion::prelude::*;

const SLOTS_PER_ISSUER: usize = 64;

fn arg(i: usize, default: usize) -> usize {
    std::env::args()
        .nth(i)
        .and_then(|a| a.parse().ok())
        .unwrap_or(default)
}

#[lamellar::main]
fn main() {
    let world = lamellar::LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    if num_pes < 2 {
        if my_pe == 0 {
            println!("wait_starvation_check needs at least 2 PEs");
        }
        return;
    }
    let issuers = arg(1, 3);
    let waits = arg(2, 20);
    let cap = Duration::from_secs(arg(3, 20) as u64);
    let max_wait = Duration::from_millis(arg(4, 2000) as u64);

    // one slot range per issuer, then the blocking puts' slot
    let len = issuers * SLOTS_PER_ISSUER + 1;
    let region = world.alloc_shared_mem_region::<u64>(len).block();
    world.barrier();

    let mut failed = false;
    if my_pe == 0 {
        let stop = Arc::new(AtomicBool::new(false));
        let issued = Arc::new(AtomicUsize::new(0));
        let mut threads = Vec::new();
        for t in 0..issuers {
            let (region, stop, issued) = (region.clone(), stop.clone(), issued.clone());
            threads.push(std::thread::spawn(move || {
                let mut i = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let slot = t * SLOTS_PER_ISSUER + (i as usize % SLOTS_PER_ISSUER);
                    // SAFETY: PE 1's copy of the region is never read, and each issuer writes its own slots.
                    unsafe { region.put_unmanaged(1, slot, i) };
                    i += 1;
                    issued.fetch_add(1, Ordering::Relaxed);
                }
            }));
        }
        // let the issuers get going
        while issued.load(Ordering::Relaxed) < 1000 {
            std::thread::yield_now();
        }

        let done_flag = Arc::new(AtomicBool::new(false));
        let starved = Arc::new(AtomicBool::new(false));
        let watchdog = {
            let (stop, done_flag, starved) = (stop.clone(), done_flag.clone(), starved.clone());
            std::thread::spawn(move || {
                let t0 = Instant::now();
                while !done_flag.load(Ordering::Relaxed) {
                    if t0.elapsed() >= cap {
                        starved.store(true, Ordering::Relaxed);
                        stop.store(true, Ordering::Relaxed);
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            })
        };

        let slot = issuers * SLOTS_PER_ISSUER;
        let mut times = Vec::with_capacity(waits);
        for w in 0..waits {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let t = Instant::now();
            // SAFETY: as for the issuers; this slot is written only here.
            unsafe { region.put_blocking(1, slot, w as u64) };
            times.push(t.elapsed());
        }
        done_flag.store(true, Ordering::Relaxed);
        let starved = starved.load(Ordering::Relaxed);
        stop.store(true, Ordering::Relaxed);
        for t in threads {
            t.join().unwrap();
        }
        watchdog.join().unwrap();
        region.wait_all();

        let mut sorted = times.clone();
        sorted.sort();
        let ms = |d: Duration| d.as_secs_f64() * 1e3;
        let max = sorted.last().copied().unwrap_or_default();
        let median = sorted.get(sorted.len() / 2).copied().unwrap_or_default();
        failed = starved || times.len() < waits || max > max_wait;
        println!(
            "wait_starvation_check PE 0: {}/{} waits, max {:.3} ms, median {:.3} ms, {} puts by {} issuers, starved={}: {}",
            times.len(),
            waits,
            ms(max),
            ms(median),
            issued.load(Ordering::Relaxed),
            issuers,
            starved,
            if failed { "FAIL" } else { "PASS" }
        );
    }
    world.barrier();
    if failed {
        std::process::exit(1);
    }
}
