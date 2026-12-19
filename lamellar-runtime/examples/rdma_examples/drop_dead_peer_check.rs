/// ------------Lamellar Example: dropping in-flight handles after a peer has died (T-10) -------------
/// A fault-injection helper, meant to be run by a script that SIGKILLs one PE: the victim (the last PE) only waits to be
/// killed; every other PE keeps starting one-sided operations on the victim's copy of a shared region, polling each
/// handle once (which posts the operation) and dropping it. Dropping a handle whose operation is still in flight waits
/// for that operation, since the network may still read or write the handle's buffers.
///
/// Once the victim is dead such an operation may never complete. The drop's wait must then end with a clear error, not
/// spin for good: on the libfabric backend with `ROFI_WAIT_TIMEOUT_MS` set, a liveness check that the dead peer fails;
/// in every case, an operation that the provider completes in error. The survivors never finish on their own, so the
/// script measures how long after the kill they end.
///
/// Prints `drop_dead_peer_check PE <n>: <ops> ops` once a second. Mode (first argument): `atomic` (fetch-add, default),
/// `get`, `put` or `mixed`, or `coll`: every PE, the victim included until it is killed, runs blocking one-element
/// `sum_all` collectives back to back (a collective that the dead peer can no longer join). The second argument caps
/// the run in seconds (default 600; with no kill, every PE then ends normally). Needs at least 2 PEs.
///----------------------------------------------------------------
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Waker};
use std::time::{Duration, Instant};

use lamellar::memregion::prelude::*;

const LEN: usize = 1 << 16;

/// Poll the future once (starting the operation) and drop it.
fn start_and_drop<F: Future>(f: F) {
    let mut f = pin!(f);
    let mut cx = Context::from_waker(Waker::noop());
    let _ = f.as_mut().poll(&mut cx);
}

#[lamellar::main]
fn main() {
    let world = lamellar::LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    if num_pes < 2 {
        if my_pe == 0 {
            println!("drop_dead_peer_check needs at least 2 PEs");
        }
        return;
    }
    let mode = std::env::args().nth(1).unwrap_or_else(|| "atomic".into());
    let cap = Duration::from_secs(
        std::env::args()
            .nth(2)
            .and_then(|a| a.parse().ok())
            .unwrap_or(600),
    );
    let start = Instant::now();
    let region = world.alloc_shared_mem_region::<u64>(LEN).block();
    world.barrier();
    let victim = num_pes - 1;
    println!("drop_dead_peer_check PE {my_pe}: ready (mode {mode}, victim PE {victim})");
    if mode == "coll" {
        let (mut ops, mut last) = (0usize, Instant::now());
        // The same count on every PE, so that the PEs leave the loop together when there is no kill (about the cap
        // at ~5 us per collective).
        let rounds = cap.as_secs() as usize * 200_000;
        while ops < rounds {
            // SAFETY: no PE writes the region during the run.
            let _ = unsafe { region.sum_all(0, 1).block() };
            ops += 1;
            if last.elapsed() >= Duration::from_secs(1) {
                println!("drop_dead_peer_check PE {my_pe}: {ops} ops");
                last = Instant::now();
            }
        }
        return;
    }
    if my_pe == victim {
        while start.elapsed() < cap {
            std::thread::sleep(Duration::from_secs(1));
        }
        return;
    }

    let mut ops = 0usize;
    let mut last = Instant::now();
    while start.elapsed() < cap {
        let i = ops % LEN;
        let kind = match mode.as_str() {
            "mixed" => ["atomic", "get", "put"][ops % 3],
            m => m,
        };
        // SAFETY (all three): nothing reads the victim's copy of the region, and `i` is inside it.
        match kind {
            "get" => start_and_drop(unsafe { region.get(victim, i) }),
            "put" => start_and_drop(unsafe { region.put(victim, i, ops as u64) }),
            _ => start_and_drop(unsafe { region.atomic_fetch_add(victim, i, 1) }),
        }
        ops += 1;
        if last.elapsed() >= Duration::from_secs(1) {
            println!("drop_dead_peer_check PE {my_pe}: {ops} ops");
            last = Instant::now();
        }
    }
}
