//! `batch_load` on an UnsafeArray or a ReadOnlyArray whose indices are all on the calling PE (LI-07) copies the values
//! straight from the local data instead of sending op AMs to the PE itself. This checks that it returns the same values
//! as before, and in the same order, for each input form and for the fallbacks.
//!
//! Every element holds `3 * global_index + 1`. Each PE then loads, and checks:
//! - all its own indices, from a `Vec`, a slice, a reversed `Vec`, with duplicates, and a one-index batch;
//! - its own indices of a sub-array (sub-array indices);
//! - its own indices plus one index on another PE (mixed: the AM path);
//! - the same on the array converted to a ReadOnlyArray, and an AtomicArray (always the AM path);
//! - LI-07-PERF1 (the locality pre-check): its own indices with one remote index at the start, middle and end,
//!   only remote indices, and local and remote indices alternating, on the UnsafeArray and the ReadOnlyArray;
//!   and a sweep of sub-arrays whose start and end fall at, before and after PE boundaries (including sub-arrays
//!   shorter than the number of PEs), each loaded with its own indices and with a remote index at the start and end.
//! - (LI-07-PERF1, deception) on a larger array, whose batches are split into several tasks: its own indices with one
//!   remote index at the end, at the start and in the middle, alternating own and remote indices, only remote
//!   indices, and own-remote-own, from a `Vec`, a slice and `.await`, and the same on a sub-array.
//!
//! Arrays: Block and Cyclic, with a length that does not divide evenly. Each PE prints one `batch_load_local ok` line
//! when every check passed and exits non-zero otherwise.
//!
//! Bench mode, `batch_load_local_test bench [N] [REPS] [CASES]` (default N = 100000, REPS = 20, CASES = local): each PE
//! times `batch_load` on an UnsafeArray<usize> of N * num_pes elements, with a barrier before each call, and prints min
//! and median microseconds per call. CASES is a comma-separated list of `local` (N own indices), `end` (N own indices
//! and one index on PE my_pe + num_pes / 2 at the end), `start` (that remote index first), `half` (N/2 own indices,
//! then N/2 remote ones), `alt` (own and remote alternating, N in all), `remote` (N remote indices), each optionally
//! followed by `:c` for a Cyclic array (Block otherwise).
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

// Remote indices of `array` (held by another PE), at most `max` of them.
fn remote_indices<A: LamellarArray<usize>>(array: &A, my_pe: usize, max: usize) -> Vec<usize> {
    (0..array.len())
        .filter(|&i| array.pe_and_offset_for_global_index(i).map(|(pe, _)| pe) != Some(my_pe))
        .take(max)
        .collect()
}

// The mixed batches for the locality pre-check: `own` with `rm[0]` at the start, in the middle and at the end, only
// remote indices, and local and remote alternating.
fn mixed_cases(own: &[usize], rm: &[usize]) -> Vec<(&'static str, Vec<usize>)> {
    let mut cases = Vec::new();
    if rm.is_empty() {
        return cases;
    }
    let mut v = vec![rm[0]];
    v.extend_from_slice(own);
    cases.push(("remote first", v));
    let mut v = own.to_vec();
    v.insert(own.len() / 2, rm[0]);
    cases.push(("remote middle", v));
    let mut v = own.to_vec();
    v.push(rm[0]);
    cases.push(("remote last", v));
    cases.push(("all remote", rm.to_vec()));
    let mut v = Vec::new();
    for k in 0..own.len().max(rm.len()) {
        if let Some(&i) = own.get(k) {
            v.push(i);
        }
        v.push(rm[k % rm.len()]);
    }
    cases.push(("alternating", v));
    cases
}

fn bench_indices(
    array: &UnsafeArray<usize>,
    my_pe: usize,
    num_pes: usize,
    case: &str,
) -> Vec<usize> {
    let own = own_indices(array, my_pe);
    let other = (my_pe + num_pes / 2) % num_pes;
    let rem = own_indices(array, if num_pes > 1 { other } else { my_pe });
    let n = own.len();
    match case {
        "local" => own,
        "end" => {
            let mut v = own;
            v.push(rem[rem.len() / 2]);
            v
        }
        "start" => {
            let mut v = vec![rem[rem.len() / 2]];
            v.extend(own);
            v
        }
        "half" => {
            let mut v = own[..n / 2].to_vec();
            v.extend(&rem[..n - n / 2]);
            v
        }
        "alt" => (0..n)
            .map(|i| if i % 2 == 0 { own[i] } else { rem[i] })
            .collect(),
        "remote" => rem,
        _ => panic!("unknown bench case {case}"),
    }
}

fn bench(world: &LamellarWorld, n: usize, reps: usize, cases: &str) {
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    for spec in cases.split(',') {
        let (case, dist) = match spec.split_once(':') {
            Some((c, "c")) => (c, Distribution::Cyclic),
            _ => (spec, Distribution::Block),
        };
        let array = UnsafeArray::<usize>::new(world, n * num_pes, dist).block();
        unsafe {
            array
                .dist_iter_mut()
                .enumerate()
                .for_each(|(i, e)| *e = val(i))
                .block();
        }
        world.barrier();
        let idx = bench_indices(&array, my_pe, num_pes, case);
        let mut times = Vec::with_capacity(reps);
        for rep in 0..reps + 2 {
            world.barrier();
            let t = Instant::now();
            let r = unsafe { array.batch_load(&idx) }.block();
            let us = t.elapsed().as_secs_f64() * 1e6;
            assert_eq!(r.len(), idx.len());
            for k in [0, idx.len() / 2, idx.len() - 1] {
                assert_eq!(r[k], val(idx[k]));
            }
            if rep >= 2 {
                times.push(us);
            }
        }
        times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!(
            "BENCH case={case} dist={dist:?} pe={my_pe} num_pes={num_pes} n={} reps={reps} min_us={:.1} median_us={:.1}",
            idx.len(),
            times[0],
            times[times.len() / 2]
        );
        world.barrier();
        drop(array);
    }
}

// LI-07-PERF1: batches with a leading local run followed by the AM path, on an array large enough that the batch is
// split into several tasks (and the local run ends inside a task's part).
fn check_mixed(world: &LamellarWorld, dist: Distribution, bad: &mut usize) {
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    if num_pes < 2 {
        return;
    }
    let d = format!("{dist:?}");
    let len = 5000 * num_pes + 3;
    let array = UnsafeArray::<usize>::new(world, len, dist).block();
    unsafe {
        array
            .dist_iter_mut()
            .enumerate()
            .for_each(|(i, e)| *e = val(i))
            .block();
    }
    world.barrier();
    for (label, a, off) in [
        ("full", array.clone(), 0),
        ("sub", array.sub_array(11..len - 5), 11),
    ] {
        let own = own_indices(&a, my_pe);
        let rem = own_indices(&a, (my_pe + 1) % num_pes);
        let n = own.len().min(rem.len());
        let mut cases: Vec<(&str, Vec<usize>)> = Vec::new();
        let mut v = own.clone();
        v.push(rem[0]);
        cases.push(("end", v));
        let mut v = vec![rem[0]];
        v.extend(&own);
        cases.push(("start", v));
        let mut v = own.clone();
        v.insert(own.len() / 3, rem[n / 2]);
        v.push(own[0]);
        cases.push(("middle", v));
        cases.push((
            "alternating",
            (0..n)
                .map(|i| if i % 2 == 0 { own[i] } else { rem[i] })
                .collect(),
        ));
        cases.push(("remote", rem[..n].to_vec()));
        let mut v = own[..n / 2].to_vec();
        v.extend(&rem[..n / 2]);
        v.extend(&own[n / 2..n]);
        cases.push(("own-remote-own", v));
        for (case, idx) in cases {
            let r = unsafe { a.batch_load(idx.clone()) }.block();
            check(&format!("{d} {label} mixed {case} vec"), &r, &idx, off, bad);
            let r = unsafe { a.batch_load(&idx[..]) }.block();
            check(
                &format!("{d} {label} mixed {case} slice"),
                &r,
                &idx,
                off,
                bad,
            );
            let r = world.block_on(unsafe { a.batch_load(&idx) });
            check(
                &format!("{d} {label} mixed {case} await"),
                &r,
                &idx,
                off,
                bad,
            );
        }
    }
    world.barrier();
    let ro = array.into_read_only().block();
    let own = own_indices(&ro, my_pe);
    let rem = own_indices(&ro, (my_pe + 1) % num_pes);
    let mut idx = own.clone();
    idx.insert(own.len() / 2, rem[0]);
    let r = ro.batch_load(idx.clone()).block();
    check(&format!("{d} read-only mixed middle"), &r, &idx, 0, bad);
    world.barrier();
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let world = LamellarWorldBuilder::new().build();
    if args.get(1).map(String::as_str) == Some("bench") {
        let n = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(100_000);
        let reps = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(20);
        let cases = args.get(4).map(String::as_str).unwrap_or("local");
        bench(&world, n, reps, cases);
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
        let rm = remote_indices(&array, my_pe, 50);
        for (name, idx) in mixed_cases(&own, &rm) {
            let r = unsafe { array.batch_load(idx.clone()) }.block();
            check(&format!("{d} unsafe {name}"), &r, &idx, 0, &mut bad);
            let r = unsafe { array.batch_load(&idx[..]) }.block();
            check(&format!("{d} unsafe slice {name}"), &r, &idx, 0, &mut bad);
        }
        // sub-arrays starting and ending at, before and after PE boundaries, and shorter than the number of PEs
        let per = len / num_pes;
        let mut starts = vec![
            0,
            1,
            5,
            per.saturating_sub(1),
            per,
            per + 1,
            len / 2,
            len - 2,
        ];
        starts.dedup();
        for &st in &starts {
            for sl in [
                1,
                2,
                num_pes.saturating_sub(1).max(1),
                num_pes + 1,
                per,
                per + 3,
                len,
            ] {
                let en = (st + sl).min(len);
                if en <= st {
                    continue;
                }
                let sub = array.sub_array(st..en);
                let sub_own = own_indices(&sub, my_pe);
                let r = unsafe { sub.batch_load(sub_own.clone()) }.block();
                check(
                    &format!("{d} unsafe sub {st}..{en}"),
                    &r,
                    &sub_own,
                    st,
                    &mut bad,
                );
                let sub_rm = remote_indices(&sub, my_pe, 3);
                for (name, idx) in mixed_cases(&sub_own, &sub_rm).into_iter().take(3) {
                    let r = unsafe { sub.batch_load(idx.clone()) }.block();
                    check(
                        &format!("{d} unsafe sub {st}..{en} {name}"),
                        &r,
                        &idx,
                        st,
                        &mut bad,
                    );
                }
            }
        }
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
        for (name, idx) in mixed_cases(&own, &rm) {
            let r = ro.batch_load(idx.clone()).block();
            check(&format!("{d} read-only {name}"), &r, &idx, 0, &mut bad);
        }
        // starts one past the first PE boundary (half way on a single PE)
        let rs = if num_pes > 1 { per + 1 } else { len / 2 };
        let ro_sub = ro.sub_array(rs..len - 2);
        let ro_sub_own = own_indices(&ro_sub, my_pe);
        let r = ro_sub.batch_load(ro_sub_own.clone()).block();
        check(
            &format!("{d} read-only sub-array"),
            &r,
            &ro_sub_own,
            rs,
            &mut bad,
        );
        let ro_sub_rm = remote_indices(&ro_sub, my_pe, 3);
        for (name, idx) in mixed_cases(&ro_sub_own, &ro_sub_rm) {
            let r = ro_sub.batch_load(idx.clone()).block();
            check(
                &format!("{d} read-only sub-array {name}"),
                &r,
                &idx,
                rs,
                &mut bad,
            );
        }
        drop(ro_sub);
        world.barrier();
        let at = ro.into_atomic().block();
        let r = at.batch_load(own.clone()).block();
        check(&format!("{d} atomic vec"), &r, &own, 0, &mut bad);
        for (name, idx) in mixed_cases(&own, &rm) {
            let r = at.batch_load(idx.clone()).block();
            check(&format!("{d} atomic {name}"), &r, &idx, 0, &mut bad);
        }
        let at_sub = at.sub_array(5..len - 3);
        let at_sub_own = own_indices(&at_sub, my_pe);
        let r = at_sub.batch_load(at_sub_own.clone()).block();
        check(
            &format!("{d} atomic sub-array"),
            &r,
            &at_sub_own,
            5,
            &mut bad,
        );
        drop(at_sub);
        world.barrier();
        check_mixed(&world, dist, &mut bad);
    }
    if bad == 0 {
        println!("batch_load_local ok pe={my_pe} num_pes={num_pes}");
    } else {
        println!("batch_load_local FAILED pe={my_pe} checks_failed={bad}");
        std::process::exit(1);
    }
}
