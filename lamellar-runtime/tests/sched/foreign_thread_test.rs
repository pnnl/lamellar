//! SCHED-ST1: work submitted from a program's own `std::thread`, which then blocks on it, runs on every executor.
//! Driven by `tests/foreign_thread.rs`; runs as a launched job (`-- --pes N`), with the executor from LAMELLAR_EXECUTOR.
//!   foreign_thread_test foreign   a user thread spawns tasks, sends AMs to every PE, and blocks on the results
use lamellar::active_messaging::prelude::*;

#[lamellar::AmData(Debug, Clone)]
struct Echo {
    v: usize,
}
#[lamellar::am]
impl LamellarAM for Echo {
    async fn exec(self) -> usize {
        self.v + lamellar::current_pe
    }
}

#[lamellar::AmData(Debug, Clone)]
struct Nop {
    v: usize,
}
#[lamellar::am]
impl LamellarAM for Nop {
    async fn exec(self) {
        std::hint::black_box(self.v);
    }
}

fn foreign(world: &LamellarWorld) {
    const N: usize = 2_000;
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    let next = (my_pe + 1) % num_pes;
    let w = world.clone();
    let th = std::thread::spawn(move || {
        // tasks, and AMs that nothing waits on but `wait_all` (the SCHED-ST1 hang)
        let hs: Vec<_> = (0..N).map(|i| w.spawn(async move { i })).collect();
        for i in 0..N {
            let _ = w.spawn_am_pe(next, Nop { v: i });
        }
        let s: usize = w.block_on_all(hs).into_iter().sum();
        w.wait_all();
        // only AMs, then `wait_all`
        for i in 0..N {
            let _ = w.spawn_am_pe(next, Nop { v: i });
        }
        w.wait_all();
        // AMs with results
        let rets: Vec<_> = (0..N)
            .map(|i| w.exec_am_pe(i % num_pes, Echo { v: i }))
            .collect();
        let r: usize = w.block_on_all(rets).into_iter().sum();
        let all = w.exec_am_all(Echo { v: 1 }).block();
        let one = w.spawn(async move { 3 }).block();
        // a task group's `wait_all`
        let tg = LamellarTaskGroup::new(w.clone());
        for i in 0..N {
            let _ = tg.spawn_am_pe(next, Nop { v: i });
        }
        tg.wait_all();
        w.wait_all();
        (s, r, all, one)
    });
    let (s, r, all, one) = th.join().expect("foreign thread panicked");
    assert_eq!(s, N * (N - 1) / 2, "spawned task results");
    let expect_r: usize = (0..N).map(|i| i + i % num_pes).sum();
    assert_eq!(r, expect_r, "AM results");
    assert_eq!(all, (0..num_pes).map(|pe| 1 + pe).collect::<Vec<_>>());
    assert_eq!(one, 3);
    world.wait_all();
    world.barrier();
    println!("FOREIGN_THREAD ok pe {my_pe}");
}

#[lamellar::main]
fn main() {
    let world = LamellarWorldBuilder::new().build();
    let mode = std::env::args().nth(1).unwrap_or_else(|| "foreign".into());
    match mode.as_str() {
        "foreign" => foreign(&world),
        m => panic!("unknown mode {m}"),
    }
}
