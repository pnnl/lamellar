/// ------------Lamellar Bandwidth: issuers alongside a blocking waiter (T-23 c IssueGate cost) -------------
/// Every PE starts `ISSUERS` plain threads (default 3) that issue small one-sided operations to the next PE back to
/// back (`put_unmanaged` or `atomic_add_unmanaged` of one u64), while the main thread is one of:
/// - `none`: no waiter, it only sleeps (the cost of the open gate on the issue path);
/// - `put_blocking`: blocking puts to the next PE, back to back (a counter wait that the issuers keep busy);
/// - `barrier`: `BARRIERS` (default 1000) world barriers.
///
/// The waiter starts once every issuer has issued 1000 operations. For `none` and `put_blocking` the issuers run `SECS`
/// seconds (default 3); for `barrier` until the barriers are done
/// (at most `3 * SECS`, so a starved waiter still ends). Every combination of op and waiter is run in turn.
///
/// Prints, per PE and combination,
/// `issue_gate_bench op=<op> waiter=<w> pe=<n> issuers=<k> issued=<n> issue_s=<s> mops=<Mops/s> waits=<n>
/// wait_p50_us=<us> wait_max_us=<us> wait_mean_us=<us>` (`mops`: all issuers of this PE together; the wait figures are 0 for `none`).
///
/// Usage: issue_gate_bench [ISSUERS] [SECS] [BARRIERS] [OP] [WAITER] (OP, WAITER: run only that op or waiter)
///----------------------------------------------------------------
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use lamellar::memregion::prelude::*;

const SLOTS_PER_ISSUER: usize = 64;
/// Operations each issuer issues before the waiter starts.
const WARMUP: usize = 1000;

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
            println!("issue_gate_bench needs at least 2 PEs");
        }
        return;
    }
    let issuers = arg(1, 3);
    let secs = Duration::from_secs(arg(2, 3) as u64);
    let barriers = arg(3, 1000);
    let dst = (my_pe + 1) % num_pes;

    // one slot range per issuer, then the blocking puts' slot
    let len = issuers * SLOTS_PER_ISSUER + 1;
    let region = world.alloc_shared_mem_region::<u64>(len).block();
    world.barrier();

    let only = |i: usize| std::env::args().nth(i).filter(|a| a != "all");
    let (only_op, only_waiter) = (only(4), only(5));
    for op in ["put", "atomic"] {
        if only_op.as_deref().is_some_and(|o| o != op) {
            continue;
        }
        for waiter in ["none", "put_blocking", "barrier"] {
            if only_waiter.as_deref().is_some_and(|w| w != waiter) {
                continue;
            }
            let stop = Arc::new(AtomicBool::new(false));
            let issued = Arc::new(AtomicUsize::new(0));
            let ready = Arc::new(AtomicUsize::new(0));
            let t0 = Instant::now();
            let mut threads = Vec::new();
            for t in 0..issuers {
                let (region, stop, issued, ready) =
                    (region.clone(), stop.clone(), issued.clone(), ready.clone());
                threads.push(std::thread::spawn(move || {
                    let mut i = 0u64;
                    let mut n = 0usize;
                    while !stop.load(Ordering::Relaxed) {
                        let slot = t * SLOTS_PER_ISSUER + (i as usize % SLOTS_PER_ISSUER);
                        // SAFETY: no PE reads the region during the run, and each issuer writes its own slots.
                        unsafe {
                            if op == "put" {
                                region.put_unmanaged(dst, slot, i);
                            } else {
                                region.atomic_add_unmanaged(dst, slot, 1);
                            }
                        }
                        i += 1;
                        n += 1;
                        if n == WARMUP {
                            ready.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    issued.fetch_add(n, Ordering::Relaxed);
                }));
            }
            // the waiter starts once every issuer is going
            while ready.load(Ordering::Relaxed) < issuers && !stop.load(Ordering::Relaxed) {
                std::thread::yield_now();
            }
            let cap = if waiter == "barrier" { secs * 3 } else { secs };
            let watchdog = {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) && t0.elapsed() < cap {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    stop.store(true, Ordering::Relaxed);
                })
            };

            let mut times = Vec::new();
            match waiter {
                "put_blocking" => {
                    let slot = issuers * SLOTS_PER_ISSUER;
                    let mut w = 0u64;
                    while !stop.load(Ordering::Relaxed) {
                        let t = Instant::now();
                        // SAFETY: as for the issuers; this slot is written only here.
                        unsafe { region.put_blocking(dst, slot, w) };
                        times.push(t.elapsed());
                        w += 1;
                    }
                }
                "barrier" => {
                    for _ in 0..barriers {
                        let t = Instant::now();
                        world.barrier();
                        times.push(t.elapsed());
                    }
                    stop.store(true, Ordering::Relaxed);
                }
                _ => {
                    while !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            }
            watchdog.join().unwrap();
            for t in threads {
                t.join().unwrap();
            }
            let issue_s = t0.elapsed().as_secs_f64();
            region.wait_all();
            world.barrier();

            times.sort();
            let us = |d: Duration| d.as_secs_f64() * 1e6;
            let p50 = times.get(times.len() / 2).copied().unwrap_or_default();
            let max = times.last().copied().unwrap_or_default();
            let mean = times.iter().sum::<Duration>() / (times.len().max(1) as u32);
            let n = issued.load(Ordering::Relaxed);
            println!(
                "issue_gate_bench op={op} waiter={waiter} pe={my_pe} issuers={issuers} issued={n} issue_s={issue_s:.3} \
                 mops={:.4} waits={} wait_p50_us={:.2} wait_max_us={:.2} wait_mean_us={:.2}",
                n as f64 / issue_s / 1e6,
                times.len(),
                us(p50),
                us(max),
                us(mean)
            );
            world.barrier();
        }
    }
}
