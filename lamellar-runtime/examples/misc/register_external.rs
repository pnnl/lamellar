/// Registers memory the process owns (a static array in the data segment) as a shared memory region and reaches it from
/// other PEs: a get, a put and an atomic add on a word of the registered range. This is the path a C OpenSHMEM program's
/// global and static data takes through `lamellar-openshmem`, so a backend that supports it can run such programs.
///
/// Prints `PASSED` on every PE, or `UNSUPPORTED` where the backend has no external registration (the single-node `shmem`
/// lamellae without `LAMELLAR_SHMEM_EXTERNAL=1`); exits non-zero on a wrong value.
use lamellar::memregion::prelude::*;

/// One page, page aligned: the shared-memory backends only register page-aligned ranges (and only with
/// `LAMELLAR_SHMEM_EXTERNAL=1`, which the shim sets for them); the others take any range.
#[repr(align(4096))]
struct Page {
    _words: [u64; LEN],
}
const LEN: usize = 512;
static mut BUF: Page = Page { _words: [0; LEN] };

#[lamellar::main]
fn main() {
    let world = lamellar::LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    // `BUF` is only accessed through this pointer and the registered region, and lives for the whole program.
    let ptr = (&raw mut BUF).cast::<u64>();

    // SAFETY: `ptr..ptr+LEN` stays valid until the region is dropped, which happens before `main` returns.
    let region =
        match unsafe { world.try_register_external_shared_mem_region::<u64>(ptr, LEN) }.block() {
            Ok(region) => region,
            Err(e) => {
                println!("PE {my_pe}: UNSUPPORTED ({e})");
                return;
            }
        };

    // every PE fills its own copy of the buffer through the plain pointer
    for i in 0..LEN {
        // SAFETY: `i < LEN`; nobody else touches this PE's copy before the barrier below.
        unsafe { *ptr.add(i) = (my_pe * 1000 + i) as u64 };
    }
    world.barrier();

    let mut ok = true;
    let peer = (my_pe + 1) % num_pes;
    let prev = (my_pe + num_pes - 1) % num_pes;

    // get one word from the next PE's copy
    // SAFETY: index 7 is in range and the peer does not write it.
    let got = unsafe { region.get(peer, 7).block() };
    let want = (peer * 1000 + 7) as u64;
    if got != want {
        println!("PE {my_pe}: get from PE {peer} gave {got}, expected {want}");
        ok = false;
    }

    // put a marker into slot 32 + my_pe of the next PE's copy
    // SAFETY: the slot is written by exactly one PE (this one) and read only after the barrier.
    unsafe {
        region
            .put(peer, 32 + my_pe, 7_000_000 + my_pe as u64)
            .block()
    };

    // every PE adds one to the word 60 of PE 0's copy
    // SAFETY: word 60 is only accessed with this atomic until the barrier.
    let _ = unsafe { region.atomic_fetch_add_blocking(0, 60, 1) };
    world.barrier();

    // SAFETY: the writers are done (barrier); this PE only reads.
    let (marker, counter, mine) = unsafe { (*ptr.add(32 + prev), *ptr.add(60), *ptr.add(3)) };
    if marker != 7_000_000 + prev as u64 {
        println!("PE {my_pe}: marker from PE {prev} is {marker}");
        ok = false;
    }
    if mine != (my_pe * 1000 + 3) as u64 {
        println!("PE {my_pe}: untouched word changed to {mine}");
        ok = false;
    }
    if my_pe == 0 {
        // word 60 held 60 + 1000*0 = 60 before the adds
        if counter != 60 + num_pes as u64 {
            println!(
                "PE 0: atomic counter is {counter}, expected {}",
                60 + num_pes
            );
            ok = false;
        }
    }
    world.barrier();
    println!("PE {my_pe}: {}", if ok { "PASSED" } else { "FAILED" });
    drop(region);
    if !ok {
        std::process::exit(1);
    }
}
