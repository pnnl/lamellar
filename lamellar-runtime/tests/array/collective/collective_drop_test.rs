//! H-14, scenario A: a collective handle dropped before it was ever polled must not wedge later collectives on the same
//! array, on any PE.
//!
//! Every PE creates the same `sum_all` and drops it unpolled, then runs `sum_all`, `broadcast_from_pe` and `sum_scatter`
//! with `.block()` and checks the results. Variants:
//! - `one`: one dropped handle;
//! - `three`: three dropped handles in a row;
//! - `behind_live`: a live `sum_all` is spawned, then a second one is created and dropped behind it; the live one must
//!   still complete with the right value.
//!
//! Element types: `u128` (no native atomic, so `AtomicArray<u128>` is a `GenericAtomicArray` and its collectives take the
//! put/get "Manual" path, which is where the ticket gate lives) and `usize` (native path).
//!
//! Usage: `collective_drop_test [u128|usize|all] -- <launcher args>` (default `all`). Each PE prints one `PASS`/`FAIL`
//! line per (type, variant); the process exits non-zero if any check failed, and a watchdog turns a hang (the H-14
//! failure mode) into a `FAIL` after 180 s.
use lamellar::BroadcastInput;
use lamellar::array::prelude::*;
use std::time::Duration;

macro_rules! run_type {
    ($world:ident, $t:ty) => {{
        let world = &$world;
        let my_pe = world.my_pe();
        let num_pes = world.num_pes();
        // local length divisible by the team size (needed by sum_scatter)
        let local_len = 2 * num_pes;
        let array = AtomicArray::<$t>::new(world, local_len * num_pes, Distribution::Block).block();
        let path = match &array {
            AtomicArray::GenericAtomicArray(_) => "manual",
            AtomicArray::NativeAtomicArray(_) => "native",
        };
        // PE p's local elements are all p + 1
        for i in 0..local_len {
            array.blocking_store(my_pe * local_len + i, (my_pe + 1) as $t);
        }
        array.wait_all();
        array.barrier();
        let total: $t = (num_pes * (num_pes + 1) / 2) as $t;

        // runs sum_all, broadcast_from_pe (root 0) and sum_scatter with `.block()` and checks them
        let check_all = |errors: &mut Vec<String>| {
            // SAFETY: every PE issues the same collectives in the same order and nothing else touches the array.
            let sum = unsafe { array.sum_all(0, local_len) }.block();
            if sum != vec![total; local_len] {
                errors.push(format!("sum_all = {sum:?}"));
            }
            let input = if my_pe == 0 { BroadcastInput::root(0) } else { BroadcastInput::not_root(0) };
            // SAFETY: as above; root 0 broadcasts its first `local_len` local elements.
            let bcast = unsafe { array.broadcast_from_pe(input, local_len) }.block();
            if my_pe != 0 && bcast != Some(vec![1 as $t; local_len]) {
                errors.push(format!("broadcast_from_pe = {bcast:?}"));
            }
            // SAFETY: as above; `local_len` is divisible by the team size.
            let scat = unsafe { array.sum_scatter(0, local_len) }.block();
            if scat != vec![total; local_len / num_pes] {
                errors.push(format!("sum_scatter = {scat:?}"));
            }
        };

        let mut ok = true;
        for variant in ["one", "three", "behind_live"] {
            let mut errors: Vec<String> = Vec::new();
            match variant {
                "one" => {
                    // SAFETY: as above (the handle is dropped unpolled on every PE).
                    drop(unsafe { array.sum_all(0, local_len) });
                }
                "three" => {
                    for _ in 0..3 {
                        // SAFETY: as above.
                        drop(unsafe { array.sum_all(0, local_len) });
                    }
                }
                _ => {
                    // SAFETY: as above.
                    let live = unsafe { array.sum_all(0, local_len) }.spawn();
                    // SAFETY: as above.
                    drop(unsafe { array.sum_all(0, local_len) });
                    let sum = live.block();
                    if sum != vec![total; local_len] {
                        errors.push(format!("live sum_all = {sum:?}"));
                    }
                }
            }
            check_all(&mut errors);
            array.wait_all();
            array.barrier();
            let t = stringify!($t);
            if errors.is_empty() {
                println!("PE {my_pe}: collective_drop_test {t} ({path}) {variant}: PASS");
            } else {
                println!("PE {my_pe}: collective_drop_test {t} ({path}) {variant}: FAIL: {}", errors.join("; "));
                ok = false;
            }
        }
        ok
    }};
}

#[lamellar::main]
fn main() {
    let which = std::env::args().nth(1).unwrap_or_else(|| "all".to_string());
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(180));
        println!(
            "collective_drop_test: FAIL: timed out after 180 s (a dropped handle wedged a later collective?)"
        );
        std::process::exit(2);
    });
    let world = LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let mut ok = true;
    match which.as_str() {
        "u128" => ok &= run_type!(world, u128),
        "usize" => ok &= run_type!(world, usize),
        "all" => {
            ok &= run_type!(world, u128);
            ok &= run_type!(world, usize);
        }
        other => {
            println!("PE {my_pe}: collective_drop_test: FAIL: unknown type {other}");
            ok = false;
        }
    }
    world.barrier();
    drop(world);
    if !ok {
        std::process::exit(1);
    }
}
