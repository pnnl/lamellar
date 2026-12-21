//! Regression check for GRWD-DROP1: a lock request on a `GlobalRwDarc` sent right after `into_globalrw` returned
//! must find the lock in place on the lock-owner PE (team rank 0).
//!
//! The lock and unlock AMs of a `GlobalRwDarc` run on team rank 0 and use that PE's copy of the `DistRwLock`. Before
//! the fix the conversion's last barrier came before each PE put its `DistRwLock` in place, so a PE that left the
//! conversion first could send a lock AM that reached rank 0 while rank 0 still held the old item; the AM then read
//! that item as a `DistRwLock` (`invalid darc inner ptr`, SIGSEGV, or a hang). Seen at 4 PEs on two nodes.
//!
//! Each iteration converts a fresh Darc (or LocalRwDarc, or a GlobalRwDarc that went back to a Darc) into a
//! GlobalRwDarc and at once takes a read, write or collective write lock, checks the value, drops everything, then
//! `wait_all` and `barrier`. `GRWD_ITERS` sets the number of rounds (default 30, 6 conversions each).
//!
//! Runs at any thread count. (At one thread per PE it used to hang in `into_darc` or `wait_all` right after a write
//! guard's drop, a separate bug, GRWD-T1, now fixed and checked by globalrw_into_after_guard_test.rs.)
//!
//! Run with e.g. `./globalrw_conversion_lock_test -- --pes 4 --threads-per-pe 4`.

use lamellar::darc::prelude::*;

#[lamellar::main]
fn main() {
    let world = LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let val = 1000 + my_pe;
    let iters: usize = std::env::var("GRWD_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30);

    for i in 0..iters {
        // Darc -> GlobalRwDarc, read lock
        let darc = Darc::new(&world, val).block().expect("PE in world team");
        let grw = darc.into_globalrw().block();
        assert_eq!(
            *grw.read().block(),
            val,
            "read after Darc::into_globalrw, round {i}"
        );
        drop(grw);
        world.wait_all();
        world.barrier();

        // Darc -> GlobalRwDarc, write lock
        let darc = Darc::new(&world, val).block().expect("PE in world team");
        let grw = darc.into_globalrw().block();
        {
            let mut w = grw.write().block();
            assert_eq!(*w, val, "write after Darc::into_globalrw, round {i}");
            *w += 1;
        }
        assert_eq!(*grw.read().block(), val + 1, "read after write, round {i}");
        drop(grw);
        world.wait_all();
        world.barrier();

        // Darc -> GlobalRwDarc, collective write lock
        let darc = Darc::new(&world, val).block().expect("PE in world team");
        let grw = darc.into_globalrw().block();
        {
            let mut w = grw.collective_write().block();
            assert_eq!(
                *w, val,
                "collective_write after Darc::into_globalrw, round {i}"
            );
            *w += 2;
        }
        assert_eq!(
            *grw.into_darc().block(),
            val + 2,
            "into_darc after collective_write, round {i}"
        );
        world.wait_all();
        world.barrier();

        // LocalRwDarc -> GlobalRwDarc, read and write locks
        let lrw = LocalRwDarc::new(&world, val)
            .block()
            .expect("PE in world team");
        let grw = lrw.into_globalrw().block();
        assert_eq!(
            *grw.read().block(),
            val,
            "read after LocalRwDarc::into_globalrw, round {i}"
        );
        *grw.write().block() += 3;
        assert_eq!(
            *grw.read().block(),
            val + 3,
            "read after write (from LocalRw), round {i}"
        );
        drop(grw);
        world.wait_all();
        world.barrier();

        // the same allocation converted twice: Darc -> GlobalRwDarc -> Darc -> GlobalRwDarc, write lock on each
        let darc = Darc::new(&world, val).block().expect("PE in world team");
        let grw = darc.into_globalrw().block();
        *grw.write().block() += 4;
        let darc = grw.into_darc().block();
        assert_eq!(*darc, val + 4, "into_darc, round {i}");
        let grw = darc.into_globalrw().block();
        assert_eq!(
            *grw.write().block(),
            val + 4,
            "write after the second into_globalrw, round {i}"
        );
        drop(grw);
        world.wait_all();
        world.barrier();
    }
    println!("PE {my_pe}: globalrw_conversion_lock ok ({iters} rounds)");
}
