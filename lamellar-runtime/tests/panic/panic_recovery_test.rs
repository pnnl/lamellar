//! H-17 follow-up: what a panic on the main thread, a user thread or a runtime thread does to the runtime.
//! Driven by `tests/panic_recovery.rs`; runs as a launched job (`-- --pes N`).
//!   panic_recovery_test caught            catch panics on main and on a user thread, then use the runtime
//!   panic_recovery_test uncaught_main <pe>  PE <pe> panics on main, uncaught (with live arrays and a Darc)
//!   panic_recovery_test uncaught_user <pe>  PE <pe> panics on a user thread that owns a world clone; main joins it
//!                                           (the join catches the panic) and then uses the runtime
//!   panic_recovery_test am_panic <pe>       an AM sent to PE <pe> panics there (on a runtime thread)
//!   panic_recovery_test am_caught <pe>      an AM sent to PE <pe> catches a panic of its own there, then the runtime
//!                                           is used (run with LAMELLAR_PANIC_ABORT=0)
//!   panic_recovery_test block_on_other_panic <pe>  on PE <pe> the main thread waits in `block_on` on a future that
//!                                           borrows its stack, and a task it runs meanwhile panics (run with 1
//!                                           thread per PE, so the main thread runs it): BE-SCHED1, the job ends with
//!                                           101 and a `catch_unwind` around the `block_on` does not see the panic
use lamellar::active_messaging::prelude::*;
use lamellar::array::prelude::*;
use lamellar::darc::prelude::*;
use std::sync::atomic::{AtomicUsize, Ordering};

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
struct Boom {
    fire: bool,
}
#[lamellar::am]
impl LamellarAM for Boom {
    async fn exec(self) {
        if self.fire {
            let name = std::thread::current()
                .name()
                .unwrap_or("unnamed")
                .to_string();
            panic!("panic_recovery_test: AM panic on thread {name}");
        }
    }
}

#[lamellar::AmData(Debug, Clone)]
struct CaughtBoom {}
#[lamellar::am]
impl LamellarAM for CaughtBoom {
    async fn exec(self) -> bool {
        let name = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .to_string();
        std::panic::catch_unwind(|| panic!("panic_recovery_test: caught in an AM on thread {name}"))
            .is_err()
    }
}

fn use_runtime(world: &LamellarWorld) {
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    let res = world.exec_am_all(Echo { v: 10 }).block();
    let expect: Vec<usize> = (0..num_pes).map(|pe| 10 + pe).collect();
    assert_eq!(res, expect, "AM results after the caught panic");
    world.barrier();
    let array = AtomicArray::<usize>::new(world, num_pes * 4, Distribution::Block).block();
    array.dist_iter().for_each(|e| e.store(0)).block();
    world.barrier();
    array
        .batch_add((0..array.len()).collect::<Vec<_>>(), 1)
        .block();
    world.barrier();
    let sum = array.sum().block();
    assert_eq!(
        sum,
        Some(num_pes * array.len()),
        "array sum after the caught panic"
    );
    let counter = Darc::new(world, AtomicUsize::new(0)).block().expect("darc");
    counter.fetch_add(1, Ordering::SeqCst);
    world.barrier();
    println!("PANIC_RECOVERY ok pe={my_pe}");
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mode = args.get(1).cloned().unwrap_or_else(|| "caught".into());
    let target: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
    let world = LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    world.barrier();
    match mode.as_str() {
        "caught" => {
            let r = std::panic::catch_unwind(|| panic!("panic_recovery_test: caught on main"));
            assert!(r.is_err());
            let w = world.clone();
            let t = std::thread::spawn(move || {
                let r = std::panic::catch_unwind(|| {
                    panic!("panic_recovery_test: caught on a user thread")
                });
                assert!(r.is_err());
                w.barrier_handle_free_check();
            });
            t.join().expect("user thread");
            use_runtime(&world);
        }
        "uncaught_main" => {
            let array = AtomicArray::<usize>::new(&world, 64, Distribution::Block).block();
            let counter = Darc::new(&world, AtomicUsize::new(0))
                .block()
                .expect("darc");
            world.barrier();
            if my_pe == target {
                panic!("panic_recovery_test: uncaught on main");
            }
            world.barrier();
            println!(
                "PANIC_RECOVERY peer passed the barrier pe={my_pe} {}",
                array.len() + counter.load(Ordering::SeqCst)
            );
        }
        "uncaught_user" => {
            if my_pe == target {
                let w = world.clone();
                let t = std::thread::spawn(move || {
                    w.barrier_handle_free_check();
                    panic!("panic_recovery_test: uncaught on a user thread");
                });
                let r = t.join();
                println!(
                    "PANIC_RECOVERY user thread joined pe={my_pe} err={}",
                    r.is_err()
                );
            }
            world.barrier();
            println!("PANIC_RECOVERY passed the barrier pe={my_pe}");
            use_runtime(&world);
        }
        "am_panic" => {
            // sent from another PE, so it runs on one of the target's worker threads
            if my_pe == (target + 1) % world.num_pes() {
                world.exec_am_pe(target, Boom { fire: true }).block();
            }
            if my_pe == target {
                // keep the main thread out of the executor so a worker thread runs the AM
                std::thread::sleep(std::time::Duration::from_secs(5));
            }
            world.barrier();
            println!("PANIC_RECOVERY passed the barrier pe={my_pe}");
        }
        "am_caught" => {
            if my_pe == (target + 1) % world.num_pes() {
                let caught = world.exec_am_pe(target, CaughtBoom {}).block();
                println!("PANIC_RECOVERY am caught pe={my_pe} caught={caught}");
            }
            if my_pe == target {
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
            world.barrier();
            use_runtime(&world);
        }
        "block_on_other_panic" => {
            if my_pe == target {
                let borrowed = vec![7u8; 64];
                let _ = world.spawn(async {
                    panic!("panic_recovery_test: a task panics while main waits in block_on");
                });
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    world.block_on(async {
                        let _b = &borrowed;
                        std::future::pending::<()>().await
                    })
                }));
                // never reached: the unwind must not go past the live block_on future
                println!(
                    "PANIC_RECOVERY unwound past block_on pe={my_pe} err={}",
                    r.is_err()
                );
            }
            world.barrier();
            println!("PANIC_RECOVERY peer passed the barrier pe={my_pe}");
        }
        _ => panic!("unknown mode {mode}"),
    }
}

trait FreeCheck {
    fn barrier_handle_free_check(&self);
}
impl FreeCheck for LamellarWorld {
    // touches the world from a user thread without a collective call
    fn barrier_handle_free_check(&self) {
        let _ = self.my_pe();
    }
}
