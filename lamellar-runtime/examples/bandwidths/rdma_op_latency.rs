/// ------------Lamellar Bandwidth/Latency: fine-grained one-sided operations -------------
/// Times single-element one-sided operations from PE 0 to PE 1 on a shared memory region, one at a time:
/// `put(..).block()`, `get(..).block()`, `atomic_fetch_add(..).block()` (each waits for its own completion), and
/// `put_blocking` (on the libfabric backend this waits on the put counter), then `world.barrier()` on every PE.
/// Each is run `ITERS` times (default 20000) after 1000 warm-up calls.
///
/// Prints one line per operation: `rdma_op_latency op=<op> iters=<n> mean_us=<us>`. Needs at least 2 PEs.
///
/// Usage: rdma_op_latency [ITERS]
///----------------------------------------------------------------
use std::time::Instant;

use lamellar::memregion::prelude::*;

const LEN: usize = 1024;
const WARMUP: usize = 1000;

fn report(op: &str, iters: usize, t: Instant) {
    let us = t.elapsed().as_secs_f64() * 1e6 / iters as f64;
    println!("rdma_op_latency op={op} iters={iters} mean_us={us:.3}");
}

#[lamellar::main]
fn main() {
    let world = lamellar::LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    if num_pes < 2 {
        if my_pe == 0 {
            println!("rdma_op_latency needs at least 2 PEs");
        }
        return;
    }
    let iters: usize = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(20000);
    // A/B harness knob: RDMA_OP_DST=last targets the last PE (on another node when PEs are placed in blocks per node),
    // a number targets that PE; the default stays PE 1
    let dst: usize = match std::env::var("RDMA_OP_DST").as_deref() {
        Ok("last") => num_pes - 1,
        Ok(v) => v
            .parse()
            .ok()
            .filter(|&d| d > 0 && d < num_pes)
            .unwrap_or(1),
        Err(_) => 1,
    };
    let region = world.alloc_shared_mem_region::<u64>(LEN).block();
    world.barrier();
    if my_pe == 0 {
        // SAFETY (all ops below): PE 1's copy is only written by PE 0, and nothing reads it but these gets and atomics,
        // which tolerate any value; every index is inside the region.
        for i in 0..WARMUP {
            unsafe { region.put(dst, i % LEN, i as u64) }.block();
            let _ = unsafe { region.get(dst, i % LEN) }.block();
            let _ = unsafe { region.atomic_fetch_add(dst, i % LEN, 1) }.block();
            unsafe { region.put_blocking(dst, i % LEN, i as u64) };
        }
        let t = Instant::now();
        for i in 0..iters {
            unsafe { region.put(dst, i % LEN, i as u64) }.block();
        }
        report("put", iters, t);
        let t = Instant::now();
        let mut sum = 0u64;
        for i in 0..iters {
            sum = sum.wrapping_add(unsafe { region.get(dst, i % LEN) }.block());
        }
        report("get", iters, t);
        let t = Instant::now();
        for i in 0..iters {
            sum = sum.wrapping_add(unsafe { region.atomic_fetch_add(dst, i % LEN, 1) }.block());
        }
        report("fetch_add", iters, t);
        let t = Instant::now();
        for i in 0..iters {
            unsafe { region.put_blocking(dst, i % LEN, i as u64) };
        }
        report("put_blocking", iters, t);
        std::hint::black_box(sum);
    }
    world.barrier();
    for _ in 0..WARMUP {
        world.barrier();
    }
    let t = Instant::now();
    for _ in 0..iters {
        world.barrier();
    }
    if my_pe == 0 {
        report("barrier", iters, t);
    }
}
