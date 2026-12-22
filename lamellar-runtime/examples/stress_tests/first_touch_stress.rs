use lamellar::LAMELLAR_THREAD_ID;
/// ------------Lamellar stress test: concurrent first use of every peer -------------------
/// UCX-EP1 (test T0). Right after start-up, `FT_TASKS` tasks on every PE each send one put, one atomic add and one get
/// to every other PE, all at once, while the main thread waits (and so progresses and flushes). The tasks run on the
/// executor threads, and the `ucx` backend picks the UCX worker by issuing thread, so this is the first use of most
/// (worker, peer) endpoints, concurrently with progress and flushes on the same workers. With
/// `LAMELLAR_UCX_WARMUP=0` (no start-up warm-up) it is the case the warm-up was added for. Run it on any backend; only
/// `ucx` has the warm-up.
///
/// Checks, on every PE: each other PE's put landed (`slot == src + 1`), each get returned 0 (a slot nobody writes), and
/// this PE's atomic counter is `(num_pes - 1) * FT_TASKS`.
///
/// Environment variables:
///   FT_TASKS   tasks per PE (default 16)
///   FT_LOOP_S  after the check, keep every task getting from every peer for this many seconds (default 0). Used to
///              test error reporting (UCX-ERR1): kill the PEs of one node during the loop and the others should end
///              with one `Lamellar ucx backend: PE .. failed in UCX` message each, not a panic per thread.
///
/// Output: one line per PE, `FIRST_TOUCH pe=.. n=.. tasks=.. threads=.. ok=1 time_s=..` (`threads`: distinct runtime threads
/// that ran a task). On a mismatch the PE prints `FIRST_TOUCH_FAIL ...` to stderr and exits with status 1.
///
/// Run (example, 2 nodes with 16 PEs each):
///   LAMELLAR_BACKEND=ucx LAMELLAR_UCX_WARMUP=0 ./target/release/examples/first_touch_stress -- \
///       --nodes 2 --pes 32 --pes-per-node 16 --threads-per-pe 4
/// --------------------------------------------------------------------
use lamellar::array::prelude::*;
use lamellar::memregion::prelude::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

#[lamellar::main]
fn main() {
    let world = lamellar::LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    let tasks: usize = std::env::var("FT_TASKS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(16)
        .max(1);
    // slot `src * tasks + t` on every PE is written only by task t of PE src
    let region = world
        .alloc_shared_mem_region::<usize>(num_pes * tasks)
        .block();
    // element `pe` lives on PE `pe`
    let counters = AtomicArray::<usize>::new(&world, num_pes, Distribution::Block).block();
    // SAFETY: no other PE writes this region before the barrier below.
    unsafe {
        for x in region.as_mut_slice().iter_mut() {
            *x = 0;
        }
    }
    counters
        .dist_iter_mut()
        .for_each(|elem| elem.store(0))
        .block();
    world.barrier();

    let seen = Arc::new(AtomicU64::new(0));
    let t0 = std::time::Instant::now();
    let handles = (0..tasks)
        .map(|t| {
            let region = region.clone();
            let counters = counters.clone();
            let seen = seen.clone();
            world.spawn(async move {
                let id = LAMELLAR_THREAD_ID.with(|id| *id);
                seen.fetch_or(1 << (id % 64), Ordering::Relaxed);
                let mut bad = 0usize;
                let mut puts = Vec::with_capacity(num_pes);
                let mut gets = Vec::with_capacity(num_pes);
                // each task starts at a different peer, so the first uses of a peer come from several threads at once
                for k in 0..num_pes {
                    let pe = (my_pe + 1 + t + k) % num_pes;
                    if pe == my_pe {
                        continue;
                    }
                    // SAFETY: slot `my_pe * tasks + t` on `pe` is written only by this task; nobody reads it until
                    // after the barrier below.
                    puts.push(unsafe { region.put(pe, my_pe * tasks + t, my_pe + 1) }.spawn());
                    counters.add_unmanaged(pe, 1);
                    // SAFETY: slot `pe * tasks + t` on `pe` is never written after the barrier above.
                    gets.push(unsafe { region.get(pe, pe * tasks + t) }.spawn());
                }
                for p in puts {
                    p.await;
                }
                for g in gets {
                    if g.await != 0 {
                        bad += 1;
                    }
                }
                bad
            })
        })
        .collect::<Vec<_>>();
    let mut bad_gets = 0;
    for h in handles {
        bad_gets += world.block_on(h);
    }
    counters.wait_all();
    world.wait_all();
    world.barrier();
    let time_s = t0.elapsed().as_secs_f64();

    let mut bad_puts = 0;
    // SAFETY: every write to this region completed before the barrier above, and none follow.
    let slots = unsafe { region.as_slice() };
    for src in (0..num_pes).filter(|&s| s != my_pe) {
        for t in 0..tasks {
            if slots[src * tasks + t] != src + 1 {
                bad_puts += 1;
            }
        }
    }
    let count = counters.load(my_pe).block();
    let expect = (num_pes - 1) * tasks;
    let ok = bad_puts == 0 && bad_gets == 0 && count == expect;
    println!(
        "FIRST_TOUCH pe={my_pe} n={num_pes} tasks={tasks} threads={} ok={} time_s={time_s:.4}",
        seen.load(Ordering::Relaxed).count_ones(),
        u8::from(ok)
    );
    world.barrier();
    let loop_s: f64 = std::env::var("FT_LOOP_S")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.0);
    if loop_s > 0.0 {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs_f64(loop_s);
        let gets = (0..tasks)
            .map(|t| {
                let region = region.clone();
                world.spawn(async move {
                    let mut n = 0usize;
                    while std::time::Instant::now() < deadline {
                        for k in 1..num_pes {
                            let pe = (my_pe + t + k) % num_pes;
                            if pe != my_pe {
                                // SAFETY: slot `pe * tasks + t` on `pe` is never written.
                                let _ = unsafe { region.get(pe, pe * tasks + t) }.await;
                                n += 1;
                            }
                        }
                    }
                    n
                })
            })
            .collect::<Vec<_>>();
        let n: usize = gets.into_iter().map(|h| world.block_on(h)).sum();
        println!("FIRST_TOUCH_LOOP pe={my_pe} gets={n}");
        world.barrier();
    }
    if !ok {
        eprintln!(
            "FIRST_TOUCH_FAIL pe={my_pe} bad_puts={bad_puts} bad_gets={bad_gets} count={count} expected={expect}"
        );
        std::process::exit(1);
    }
}
