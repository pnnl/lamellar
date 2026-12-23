//! `batch_load` on an UnsafeArray or a ReadOnlyArray whose indices are all on the calling PE (LI-07) copies the values
//! straight from the local data instead of sending op AMs to the PE itself. This checks that it returns the same values
//! as before, and in the same order, for each input form and for the fallbacks.
//!
//! Every element holds `3 * global_index + 1`. Each PE then loads, and checks:
//! - all its own indices, from a `Vec`, a slice, a reversed `Vec`, with duplicates, and a one-index batch;
//! - its own indices of a sub-array (sub-array indices);
//! - its own indices plus one index on another PE (mixed: the AM path);
//! - the same on the array converted to a ReadOnlyArray, and an AtomicArray (always the AM path).
//!
//! Arrays: Block and Cyclic, with a length that does not divide evenly. Each PE prints one `batch_load_local ok` line
//! when every check passed and exits non-zero otherwise.
//!
//! Bench mode, `batch_load_local_test bench [N] [REPS]` (default N = 100000, REPS = 20): each PE times `batch_load` of N
//! of its own indices on an UnsafeArray<usize> (Block) and prints min and median microseconds per call.
use lamellar::array::prelude::*;
use std::time::Instant;

fn val(i: usize) -> usize {
    3 * i + 1
}

fn own_indices<A: LamellarArray<usize>>(array: &A, my_pe: usize) -> Vec<usize> {
    (0..array.len())
        .filter(|&i| array.pe_and_offset_for_global_index(i).map(|(pe, _)| pe) == Some(my_pe))
        .collect()
}

fn check(label: &str, got: &[usize], idx: &[usize], offset: usize, bad: &mut usize) {
    let want: Vec<usize> = idx.iter().map(|&i| val(i + offset)).collect();
    if got != want.as_slice() {
        *bad += 1;
        let first = got.iter().zip(&want).position(|(a, b)| a != b);
        println!(
            "FAIL {label}: got {} values, want {}, first difference at {first:?}",
            got.len(),
            want.len()
        );
    }
}

fn bench(world: &LamellarWorld, n: usize, reps: usize) {
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    let array = UnsafeArray::<usize>::new(world, n * num_pes, Distribution::Block).block();
    unsafe {
        array
            .dist_iter_mut()
            .enumerate()
            .for_each(|(i, e)| *e = val(i))
            .block();
    }
    world.barrier();
    let idx = own_indices(&array, my_pe);
    let mut times = Vec::with_capacity(reps);
    for rep in 0..reps + 2 {
        let t = Instant::now();
        let r = unsafe { array.batch_load(&idx) }.block();
        let us = t.elapsed().as_secs_f64() * 1e6;
        assert_eq!(r.len(), idx.len());
        assert_eq!(r[idx.len() / 2], val(idx[idx.len() / 2]));
        if rep >= 2 {
            times.push(us);
        }
    }
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!(
        "BENCH pe={my_pe} num_pes={num_pes} n={} reps={reps} min_us={:.1} median_us={:.1}",
        idx.len(),
        times[0],
        times[times.len() / 2]
    );
    world.barrier();
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let world = LamellarWorldBuilder::new().build();
    if args.get(1).map(String::as_str) == Some("bench") {
        let n = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(100_000);
        let reps = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(20);
        bench(&world, n, reps);
        return;
    }
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    let len = 1000 * num_pes + 7;
    let mut bad = 0;
    for dist in [Distribution::Block, Distribution::Cyclic] {
        let d = format!("{dist:?}");
        let array = UnsafeArray::<usize>::new(&world, len, dist).block();
        unsafe {
            array
                .dist_iter_mut()
                .enumerate()
                .for_each(|(i, e)| *e = val(i))
                .block();
        }
        world.barrier();
        let own = own_indices(&array, my_pe);
        // a remote index, if any other PE holds one
        let remote = (0..len)
            .find(|&i| array.pe_and_offset_for_global_index(i).map(|(pe, _)| pe) != Some(my_pe));

        let r = unsafe { array.batch_load(own.clone()) }.block();
        check(&format!("{d} unsafe vec"), &r, &own, 0, &mut bad);
        let r = unsafe { array.batch_load(&own[..]) }.block();
        check(&format!("{d} unsafe slice"), &r, &own, 0, &mut bad);
        let rev: Vec<usize> = own.iter().rev().copied().collect();
        let r = unsafe { array.batch_load(rev.clone()) }.block();
        check(&format!("{d} unsafe reversed"), &r, &rev, 0, &mut bad);
        if !own.is_empty() {
            let dup = vec![own[0], own[own.len() - 1], own[0], own[0]];
            let r = unsafe { array.batch_load(dup.clone()) }.block();
            check(&format!("{d} unsafe duplicates"), &r, &dup, 0, &mut bad);
            let one = vec![own[own.len() / 2]];
            let r = unsafe { array.batch_load(one.clone()) }.block();
            check(&format!("{d} unsafe one index"), &r, &one, 0, &mut bad);
            let r = unsafe { array.load(own[0]) }.block();
            check(&format!("{d} unsafe load"), &[r], &own[..1], 0, &mut bad);
        }
        if let Some(rm) = remote {
            let mut mixed = own.clone();
            mixed.insert(mixed.len() / 2, rm);
            let r = unsafe { array.batch_load(mixed.clone()) }.block();
            check(&format!("{d} unsafe mixed"), &r, &mixed, 0, &mut bad);
        }
        // a sub-array starting at 5: its indices are global - 5
        let sub = array.sub_array(5..len - 3);
        let sub_own = own_indices(&sub, my_pe);
        let r = unsafe { sub.batch_load(sub_own.clone()) }.block();
        check(&format!("{d} unsafe sub-array"), &r, &sub_own, 5, &mut bad);
        // async form
        let r = world.block_on(unsafe { array.batch_load(own.clone()) });
        check(&format!("{d} unsafe await"), &r, &own, 0, &mut bad);
        drop(sub);
        world.barrier();

        let ro = array.into_read_only().block();
        let r = ro.batch_load(own.clone()).block();
        check(&format!("{d} read-only vec"), &r, &own, 0, &mut bad);
        if let Some(rm) = remote {
            let mut mixed = own.clone();
            mixed.push(rm);
            let r = ro.batch_load(mixed.clone()).block();
            check(&format!("{d} read-only mixed"), &r, &mixed, 0, &mut bad);
        }
        world.barrier();
        let at = ro.into_atomic().block();
        let r = at.batch_load(own.clone()).block();
        check(&format!("{d} atomic vec"), &r, &own, 0, &mut bad);
        world.barrier();
    }
    if bad == 0 {
        println!("batch_load_local ok pe={my_pe} num_pes={num_pes}");
    } else {
        println!("batch_load_local FAILED pe={my_pe} checks_failed={bad}");
        std::process::exit(1);
    }
}
