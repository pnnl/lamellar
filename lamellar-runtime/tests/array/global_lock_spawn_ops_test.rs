//! Regression check for GLA-SLOW1: many single-element `GlobalLockArray` ops in flight at once must finish in time
//! linear in their number.
//!
//! Each single-element op takes the array's global write lock on the lock-owner PE (team rank 0). Before the FIFO
//! waiter queue every waiting request re-polled the lock, so with `n` ops in flight each grant cost O(n) polls and
//! the whole loop O(n^2): 5000 `add().spawn()` per PE on 2 PEs took about 30 s (one node per PE), against well under
//! a second now. Also a sanity check of the queue's read/write ordering: a write lock requested on PE 0 while the
//! other PEs keep taking read locks is granted, and its update is seen.
//!
//! Every PE spawns `GLA_OPS` (default 5000) `add(i, 1)` on random indices, `wait_all`s, and checks the sum. Fails if
//! the ops take longer than `GLA_OPS_LIMIT_S` (default 20 s).
//!
//! Run with e.g. `./global_lock_spawn_ops_test -- --pes 2 --threads-per-pe 4`.

use lamellar::array::prelude::*;
use rand::{Rng, SeedableRng, rngs::StdRng};
use std::time::{Duration, Instant};

fn env_or<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

#[lamellar::main]
fn main() {
    let world = LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    let ops: usize = env_or("GLA_OPS", 5000);
    let limit = Duration::from_secs_f64(env_or("GLA_OPS_LIMIT_S", 20.0));

    let len = 100 * num_pes;
    let array = GlobalLockArray::<usize>::new(&world, len, Distribution::Block).block();
    let mut rng = StdRng::seed_from_u64(11 + my_pe as u64);
    world.barrier();

    // 1. many single-element ops in flight
    let t = Instant::now();
    for _ in 0..ops {
        let _ = array.add(rng.random_range(0..len), 1).spawn();
    }
    array.wait_all();
    let mine = t.elapsed();
    world.barrier();
    let all = t.elapsed();
    let sum: usize = array
        .read_lock()
        .block()
        .sum()
        .block()
        .expect("non-empty array");
    assert_eq!(sum, ops * num_pes, "sum after {ops} adds per PE");
    println!(
        "PE {my_pe}: {ops} spawned adds in {:.3} s ({:.3} s until all PEs were done)",
        mine.as_secs_f64(),
        all.as_secs_f64()
    );
    assert!(
        all < limit,
        "{ops} spawned GlobalLockArray adds per PE on {num_pes} PEs took {:.1} s (limit {:.1} s)",
        all.as_secs_f64(),
        limit.as_secs_f64()
    );
    world.barrier();

    // 2. a write lock requested while other PEs keep taking read locks is granted, and the readers queued behind it
    // see its update
    let rounds = 200;
    if my_pe == 0 {
        let t = Instant::now();
        {
            let mut w = array.write_local_data().block();
            w[0] += 1_000_000;
        }
        let waited = t.elapsed();
        println!(
            "PE 0: write lock among readers granted after {:.3} s",
            waited.as_secs_f64()
        );
        assert!(waited < limit, "write lock among readers took {waited:?}");
    } else {
        for _ in 0..rounds {
            let r = array.read_local_data().block();
            std::hint::black_box(r[0]);
        }
    }
    world.barrier();
    let v = array.load(0).block();
    assert_eq!(v / 1_000_000, 1, "PE 0's write is visible");
    world.barrier();
    println!("PE {my_pe}: global_lock_spawn_ops ok");
}
