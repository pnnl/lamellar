/// ------------Lamellar Example: dropping RDMA get handles while the get is in flight (H-9) -------------
/// Issues `get`, `get_buffer` and `get_into_buffer` from a peer, polls each handle once (which starts the get) and
/// then drops it, so the handle's destination is freed while a network backend may still be writing it. A drop must
/// wait for the transfer first. After every round the example reuses freshly allocated heap buffers and checks that
/// nothing scribbled on them, then checks that ordinary gets still return the right data.
///
/// On the shared-memory and local backends gets complete immediately, so this only checks that dropping a started
/// handle is harmless; on the network backends it exercises the in-flight drop. Each PE prints
/// `get_drop_in_flight PE <n>: <checks> checks, <failures> failures` and the example exits with status 1 on a failure.
/// Needs at least 2 PEs.
///----------------------------------------------------------------
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Waker};

use lamellar::memregion::prelude::*;

const REGION_LEN: usize = 4 << 20;
const ROUNDS: usize = 20;

fn pattern(pe: usize, i: usize) -> u8 {
    (i.wrapping_mul(31).wrapping_add(pe * 17 + 7) & 0xff) as u8
}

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
            println!("get_drop_in_flight needs at least 2 PEs");
        }
        return;
    }

    let region = world.alloc_shared_mem_region::<u8>(REGION_LEN).block();
    let src = world.alloc_one_sided_mem_region::<u8>(REGION_LEN);
    // SAFETY: `src` is this PE's private one-sided region; nothing else accesses it.
    for (i, e) in unsafe { src.as_mut_slice() }.iter_mut().enumerate() {
        *e = pattern(my_pe, i);
    }
    // SAFETY: each PE writes only its own copy of the region, before the barrier that precedes every read.
    unsafe { region.put_buffer(my_pe, 0, src.clone()) }.block();
    world.barrier();

    let peer = (my_pe + 1) % num_pes;
    let sizes = [8usize, 4096, 65536, 1 << 20, REGION_LEN];
    let mut checks = 0usize;
    let mut failures = 0usize;

    for _ in 0..ROUNDS {
        for &size in &sizes {
            // SAFETY (the three gets): the region is not written while they run (every PE wrote its segment before
            // the barrier), and the range is inside the region.
            start_and_drop(unsafe { region.get(peer, size - 1) });
            // SAFETY: as above.
            start_and_drop(unsafe { region.get_buffer(peer, 0, size) });
            let lb = LamellarBuffer::from_vec(&world, vec![0u8; size]);
            // SAFETY: as above; the handle owns `lb`, so dropping it frees the destination.
            start_and_drop(unsafe { region.get_into_buffer(peer, 0, lb) });
            // Freshly allocated buffers likely reuse the memory the dropped handles freed; a get still running into
            // it would overwrite the marker.
            for _ in 0..4 {
                let canary = vec![0x5Au8; size];
                std::hint::black_box(&canary);
                checks += 1;
                if canary.iter().any(|&b| b != 0x5A) {
                    eprintln!(
                        "size {size}: a freed get destination was written after its handle was dropped"
                    );
                    failures += 1;
                }
            }
        }
    }

    // Ordinary gets still work and return the peer's data.
    for &size in &sizes {
        // SAFETY: as for the dropped gets above.
        let buf = unsafe { region.get_buffer(peer, 0, size) }.block();
        checks += 1;
        if buf.len() != size || (0..size).any(|i| buf[i] != pattern(peer, i)) {
            eprintln!("get_buffer of {size} bytes from PE {peer} returned wrong data");
            failures += 1;
        }
        // SAFETY: as above.
        let v = unsafe { region.get(peer, size - 1) }.block();
        checks += 1;
        if v != pattern(peer, size - 1) {
            eprintln!("get at {} from PE {peer} returned {v}", size - 1);
            failures += 1;
        }
    }

    world.barrier();
    println!("get_drop_in_flight PE {my_pe}: {checks} checks, {failures} failures");
    if failures != 0 {
        std::process::exit(1);
    }
}
