//! Regression test: a collective run through a GlobalLockArray sub-array must address each PE's window of the
//! sub-array, not the start of that PE's whole allocation.
//!
//! `sum_all(0, 1)` adds up, across PEs, the element at index 0 of each PE's local window of the sub-array. On a
//! PE where the sub-array starts part-way into that PE's data, a remote read that ignored the window start returned
//! the element at the start of the PE's allocation instead, so the sum was too small.
use lamellar::array::prelude::*;

const LEN: usize = 32;
const BASE: u64 = 0x10203;

fn value(global_index: usize) -> u64 {
    BASE + global_index as u64
}

#[lamellar::main]
fn main() {
    let world = lamellar::LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    assert!(
        (2..=4).contains(&num_pes),
        "this test needs between 2 and 4 PEs, so that every PE owns an element of every sub-array range"
    );

    let mut failures = 0;
    for dist in [Distribution::Block, Distribution::Cyclic] {
        for range in [4..28, 3..29, 0..LEN] {
            let parent = GlobalLockArray::<u64>::new(&world, LEN, dist).block();
            {
                let mut local = parent.write_local_data().block();
                for g in 0..LEN {
                    let (pe, offset) = parent.pe_and_offset_for_global_index(g).unwrap();
                    if pe == my_pe {
                        local[offset] = value(g);
                    }
                }
            }
            parent.barrier();

            let sub = parent.sub_array(range.clone());
            // The first element of the sub-array that lives on each PE.
            let expected: u64 = (0..num_pes)
                .map(|pe| {
                    let g = range
                        .clone()
                        .find(|g| parent.pe_and_offset_for_global_index(*g).unwrap().0 == pe)
                        .unwrap_or_else(|| panic!("PE {pe} owns no element of {range:?}"));
                    value(g)
                })
                .sum();
            let guard = sub.collective_write_local_data().block();
            let result = guard.sum_all(0, 1).block();
            let ok = result == vec![expected];
            println!(
                "globallock_subarray_collective dist={dist:?} range={range:?} PE={my_pe} expected={expected} actual={result:?} {}",
                if ok { "ok" } else { "MISMATCH" }
            );
            if !ok {
                failures += 1;
            }
            drop(guard);
            sub.barrier();
            drop(sub);
            parent.barrier();
        }
    }
    world.barrier();
    if failures != 0 {
        eprintln!("globallock_subarray_collective PE {my_pe}: {failures} failures");
        std::process::exit(1);
    }
    println!("globallock_subarray_collective PE {my_pe}: all checks passed");
}
