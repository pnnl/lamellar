//! Microbenchmark of the per-call cost of `block_on` and of blocking on a task, on the main thread and on a program's
//! own thread (one PE): the paths the blocking-call warning check and its bookkeeping sit on (SCHED-WARN1).
//! Usage: `block_on_overhead [iterations]`; prints ns per call, best of 5 rounds, for each path.
use lamellar::active_messaging::prelude::*;
use std::time::Instant;

fn best_ns(iters: usize, mut f: impl FnMut()) -> f64 {
    (0..5)
        .map(|_| {
            let t = Instant::now();
            for _ in 0..iters {
                f();
            }
            t.elapsed().as_nanos() as f64 / iters as f64
        })
        .fold(f64::INFINITY, f64::min)
}

fn bench(world: &LamellarWorld, iters: usize, thread: &str) {
    let block_on = best_ns(iters, || {
        std::hint::black_box(world.block_on(async { std::hint::black_box(1usize) }));
    });
    let task_block = best_ns(iters / 4, || {
        std::hint::black_box(world.spawn(async { std::hint::black_box(1usize) }).block());
    });
    let wait_all = best_ns(iters, || world.wait_all());
    println!(
        "BLOCK_ON_OVERHEAD {thread:<6} block_on {block_on:8.1} ns  spawn+block {task_block:8.1} ns  wait_all(idle) {wait_all:8.1} ns"
    );
}

#[lamellar::main]
fn main() {
    let iters: usize = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(200_000);
    let world = LamellarWorldBuilder::new().build();
    bench(&world, iters, "main");
    let w = world.clone();
    std::thread::spawn(move || bench(&w, iters, "user"))
        .join()
        .expect("user thread");
    world.barrier();
}
