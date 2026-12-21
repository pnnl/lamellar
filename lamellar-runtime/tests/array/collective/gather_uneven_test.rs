//! Regression check for LI-08: gathers on an array whose PEs hold different numbers of elements.
//!
//! With `len % num_pes != 0` a `Block` or `Cyclic` array has PEs with different local lengths. The native gathers trust
//! that every PE passed the same `len`; a caller that passes its own `num_elems_local()` gave each PE a different one,
//! and each PE then sized the result from its own length and read that many elements from every peer: short PEs
//! silently lost elements and long PEs got padding.
//!
//! `gather_uneven_test ok` (any number of PEs): on `UnsafeArray`, `AtomicArray`, `GlobalLockArray` and
//! `NetworkAtomicArray`, `Block` and `Cyclic`, lengths `3 * num_pes + r` for a few `r`, every PE gathers the same
//! `len` (the smallest local length) with `gather_all`, `gather_all_into_buffer` and `gather_at_pe`, and checks the
//! result. Prints `PE <n>: gather_uneven ok`.
//!
//! `gather_uneven_test mismatch <array>` (2 or more PEs): every PE calls `gather_all(0, num_elems_local())` on an
//! uneven `Block` array of type `<array>` (`UnsafeArray`, `AtomicArray`, `GlobalLockArray` or `NetworkAtomicArray`). The
//! fix makes that panic on every PE with the H-14 mismatch message; without it the call returned, and this prints
//! `PE <n>: gather_uneven WRONG RESULT` and exits with status 3 when the data is wrong.

use lamellar::array::prelude::*;
use lamellar::memregion::prelude::*;

const KINDS: [&str; 4] = [
    "UnsafeArray",
    "AtomicArray",
    "GlobalLockArray",
    "NetworkAtomicArray",
];

fn value(pe: usize, j: usize) -> usize {
    pe * 100_000 + j
}

/// An UnsafeArray whose local element `j` on PE `pe` is `value(pe, j)`.
fn filled(world: &LamellarWorld, len: usize, dist: Distribution) -> UnsafeArray<usize> {
    let array = UnsafeArray::<usize>::new(world, len, dist).block();
    let my_pe = world.my_pe();
    // SAFETY: no other access to the array before the barrier
    unsafe {
        for (j, x) in array.local_as_mut_slice().iter_mut().enumerate() {
            *x = value(my_pe, j);
        }
    }
    array.barrier();
    array
}

/// `gather_all(0, len)`, `gather_all_into_buffer(0, len, ..)` and `gather_at_pe(0, len, 0)` on the array of kind `kind`
/// made from `array`. The `gather_at_pe` result is `None` off the root (PE 0).
fn gathers(
    world: &LamellarWorld,
    kind: &str,
    array: UnsafeArray<usize>,
    len: usize,
) -> (Vec<usize>, Vec<usize>, Option<Vec<usize>>) {
    let num_pes = world.num_pes();
    let buf = world.alloc_one_sided_mem_region::<usize>((num_pes * len).max(1));
    let copy = |buf: &OneSidedMemoryRegion<usize>| {
        // SAFETY: the gather into the buffer has completed and nothing else writes it
        unsafe { buf.as_slice()[..num_pes * len].to_vec() }
    };
    // SAFETY (the unsafe gathers): every PE calls them in the same order, nothing else touches the arrays meanwhile
    match kind {
        "UnsafeArray" => unsafe {
            let a = array.gather_all(0, len).block();
            array
                .gather_all_into_buffer(0, len, buf.clone().into())
                .block();
            let r = array.gather_at_pe(0, len, 0).block();
            (a, copy(&buf), r)
        },
        "AtomicArray" => {
            let array = array.into_atomic().block();
            unsafe {
                let a = array.gather_all(0, len).block();
                array
                    .gather_all_into_buffer(0, len, buf.clone().into())
                    .block();
                let r = array.gather_at_pe(0, len, 0).block();
                (a, copy(&buf), r)
            }
        }
        "GlobalLockArray" => {
            let array = array.into_global_lock().block();
            let guard = array.collective_write_local_data().block();
            let a = guard.gather_all(0, len).block();
            guard
                .gather_all_into_buffer(0, len, buf.clone().into())
                .block();
            let r = guard.gather_at_pe(0, len, 0).block();
            (a, copy(&buf), r)
        }
        "NetworkAtomicArray" => {
            let array = array.into_network_atomic().block();
            unsafe {
                let a = array.gather_all(0, len).block();
                array
                    .gather_all_into_buffer(0, len, buf.clone().into())
                    .block();
                let r = array.gather_at_pe(0, len, 0).block();
                (a, copy(&buf), r)
            }
        }
        other => panic!("unknown array kind {other}"),
    }
}

fn expected(num_pes: usize, len: usize) -> Vec<usize> {
    (0..num_pes)
        .flat_map(|pe| (0..len).map(move |j| value(pe, j)))
        .collect()
}

fn ok_mode(world: &LamellarWorld) {
    let num_pes = world.num_pes();
    let my_pe = world.my_pe();
    let mut rs = vec![0, 1, num_pes.saturating_sub(1)];
    rs.sort_unstable();
    rs.dedup();
    for kind in KINDS {
        for dist in [Distribution::Block, Distribution::Cyclic] {
            for &r in &rs {
                let total = 3 * num_pes + r;
                let array = filled(world, total, dist);
                let len = total / num_pes; // the smallest local length
                let (a, b, c) = gathers(world, kind, array, len);
                let want = expected(num_pes, len);
                let what = format!("{kind} {dist:?} total {total} len {len}");
                assert_eq!(a, want, "PE {my_pe}: gather_all, {what}");
                assert_eq!(b, want, "PE {my_pe}: gather_all_into_buffer, {what}");
                if let Some(c) = c {
                    assert_eq!(c, want, "PE {my_pe}: gather_at_pe, {what}");
                }
                world.barrier();
            }
        }
    }
    println!("PE {my_pe}: gather_uneven ok");
}

fn mismatch_mode(world: &LamellarWorld, kind: &str) {
    let num_pes = world.num_pes();
    let my_pe = world.my_pe();
    assert!(num_pes >= 2, "mismatch mode needs 2 or more PEs");
    let total = 3 * num_pes + 1; // PE 0 holds one element more than the others
    let array = filled(world, total, Distribution::Block);
    let mine = array.num_elems_local();
    let got = match kind {
        // SAFETY: every PE calls it, nothing else touches the array
        "UnsafeArray" => unsafe { array.gather_all(0, mine).block() },
        "AtomicArray" => unsafe { array.into_atomic().block().gather_all(0, mine).block() },
        "GlobalLockArray" => {
            let array = array.into_global_lock().block();
            let guard = array.collective_write_local_data().block();
            guard.gather_all(0, mine).block()
        }
        "NetworkAtomicArray" => unsafe {
            array
                .into_network_atomic()
                .block()
                .gather_all(0, mine)
                .block()
        },
        other => panic!("unknown array kind {other}"),
    };
    // what a correct all-gather of every PE's whole local part would be
    let want: Vec<usize> = (0..num_pes)
        .flat_map(|pe| {
            let n = total / num_pes + usize::from(pe < total % num_pes);
            (0..n).map(move |j| value(pe, j))
        })
        .collect();
    if got != want {
        println!(
            "PE {my_pe}: gather_uneven WRONG RESULT ({kind}): {} elements, expected {}",
            got.len(),
            want.len()
        );
        std::process::exit(3);
    }
    println!("PE {my_pe}: gather_uneven mismatch returned the right data");
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let world = LamellarWorldBuilder::new().build();
    match args.get(1).map(String::as_str) {
        Some("mismatch") => {
            mismatch_mode(&world, args.get(2).map_or("UnsafeArray", String::as_str))
        }
        _ => ok_mode(&world),
    }
}
