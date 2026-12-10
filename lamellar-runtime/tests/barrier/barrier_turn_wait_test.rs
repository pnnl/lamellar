//! Regression check for the barrier's turn wait (review finding CORE-11, fix H-16).
//!
//! When several threads on one PE call `barrier()` at once, each draws a barrier id and all but the first wait
//! their turn for the earlier barriers on this PE to complete. That wait used to give up after
//! `LAMELLAR_DEADLOCK_WARNING_TIMEOUT` seconds and let the thread run its own barrier rounds while the earlier
//! one was still in flight: two threads then race their puts into the same peer slot (a later id can be
//! overwritten by an earlier one, and the peer waits forever) and `cur_barrier_id` can be stored out of order.
//! Both are races, so they are not reproduced deterministically here. The wait now warns and keeps waiting.
//!
//! What this check does establish: the timeout branch of the turn wait is exercised (PE 1 arrives 3 s late, the
//! timeout is 1 s, so PE 0's second thread waits past it), the barrier still completes, and three follow-up
//! barriers each finish promptly, i.e. the PE's barrier sequence has not been left out of step. Run with two PEs:
//!
//! `LAMELLAR_DEADLOCK_WARNING_TIMEOUT=1 ./barrier_turn_wait_test -- --pes 2`

use std::time::{Duration, Instant};

use lamellar::ActiveMessaging;

#[lamellar::main]
fn main() {
    let world = lamellar::LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    assert!(
        num_pes >= 2,
        "this check needs at least two PEs (got {num_pes}); run with `-- --pes 2`"
    );
    world.barrier();

    // Phase 1: two barriers in flight on every PE; PE 1 enters late so PE 0's second thread waits its turn
    // past the timeout.
    if my_pe == 1 {
        std::thread::sleep(Duration::from_secs(3));
    }
    let w1 = world.clone();
    let w2 = world.clone();
    let t1 = std::thread::spawn(move || w1.barrier());
    // Let the first thread draw its barrier id before the second one does.
    std::thread::sleep(Duration::from_millis(100));
    let t2 = std::thread::spawn(move || w2.barrier());
    t1.join().expect("first barrier thread panicked");
    t2.join().expect("second barrier thread panicked");

    // Phase 2: three more barriers, each must complete promptly. Before the fix, a PE whose
    // `cur_barrier_id` had gone backwards spent a whole timeout in the turn wait on each of these.
    for i in 0..3 {
        let start = Instant::now();
        world.barrier();
        let took = start.elapsed();
        assert!(
            took < Duration::from_millis(700),
            "[PE {my_pe}] follow-up barrier {i} took {took:?}; the PE's barrier sequence is out of step"
        );
    }
    if my_pe == 0 {
        println!("barrier_turn_wait: ok");
    }
}
