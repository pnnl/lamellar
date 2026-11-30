//! `NetworkAtomicArray` operation test: one operation class on one element type, issued from every PE through both the
//! batched and the single-element paths, then checked against a value that only holds if no update was lost.
//!
//! Usage: `network_atomic_ops_test <op> <Block|Cyclic> <elem> <len> -- <launcher args>`
//!
//! 8-bit elements are not covered here: the UCX backends have no atomics for them (see `network_atomic_unsupported`).
//! Floating point is not covered: `NetworkAtomicArray` is integer-only for the bitwise and remainder operations, and the
//! float arithmetic is covered by `AtomicArray`.
use lamellar::array::prelude::*;

macro_rules! run {
    ($t:ty, $world:ident, $op:expr, $len:expr, $dist:expr) => {{
        let world = &$world;
        let len: usize = $len;
        let num_pes = world.num_pes();
        let my_pe = world.my_pe();
        let array = NetworkAtomicArray::<$t>::new(world, len, $dist).block();
        // an element type the backend has no atomics for (UCX has none for 8- and 16-bit elements) makes the array panic when
        // an operation is issued; the example reports it as unsupported instead, like the other examples do
        let needed: &[&str] = match $op {
            "add" | "fetch_add" => &["load", "store", "add"],
            "sub" => &["load", "store", "sub"],
            "mul" => &["load", "store", "mul"],
            "div" => &["load", "store", "div"],
            "rem" => &["load", "store", "rem"],
            "bit_or" => &["load", "store", "bit_or"],
            "bit_and" => &["load", "store", "bit_and"],
            "bit_xor" => &["load", "store", "bit_xor"],
            "swap" => &["load", "store", "swap"],
            "compare_exchange" => &["load", "store", "compare_exchange"],
            "load_store" => &["load", "store"],
            other => panic!("unsupported op {other}"),
        };
        if !array.supports_ops(needed) {
            println!(
                "PE {}: network_atomic_ops_test {}: UNSUPPORTED (this backend has no atomics for {} elements)",
                world.my_pe(),
                $op,
                stringify!($t)
            );
            return;
        }
        let all: Vec<usize> = (0..len).collect();
        let evens: Vec<usize> = (0..len).filter(|i| i % 2 == 0).collect();
        let odds: Vec<usize> = (0..len).filter(|i| i % 2 == 1).collect();
        let p = num_pes as $t;
        let bit: $t = (1 as $t) << my_pe;
        let all_bits: $t = ((1 as $t) << num_pes) - 1;

        // set every element to `v` (PE 0 does it; everyone waits)
        let reset = |v: $t| {
            array.barrier();
            if my_pe == 0 {
                for i in 0..len {
                    array.blocking_store(i, v);
                }
            }
            array.barrier();
        };
        let finish = || {
            array.wait_all();
            array.barrier();
        };

        let valid: Box<dyn Fn($t) -> bool> = match $op {
            "add" => {
                reset(0);
                let _ = array.batch_add(all.clone(), 1).spawn();
                for i in 0..len {
                    array.add_unmanaged(i, 1);
                }
                finish();
                Box::new(move |v| v == 2 * p)
            }
            "sub" => {
                reset(2 * p);
                let _ = array.batch_sub(all.clone(), 1).spawn();
                for i in 0..len {
                    array.sub_unmanaged(i, 1);
                }
                finish();
                Box::new(move |v| v == 0)
            }
            "mul" => {
                // 2^(2 * num_pes): at most 2^8 for 4 PEs
                reset(1);
                let _ = array.batch_mul(all.clone(), 2).spawn();
                for i in 0..len {
                    array.mul_unmanaged(i, 2);
                }
                finish();
                Box::new(move |v| v == (1 as $t) << (2 * num_pes))
            }
            "div" => {
                reset((1 as $t) << (2 * num_pes));
                let _ = array.batch_div(all.clone(), 2).spawn();
                for i in 0..len {
                    array.div_unmanaged(i, 2);
                }
                finish();
                Box::new(move |v| v == 1)
            }
            "rem" => {
                // 1000 % 7 == 6 and 6 % 7 == 6: any order of the remainders ends at 6
                reset(1000);
                let _ = array.batch_rem(all.clone(), 7).spawn();
                for i in 0..len {
                    array.rem_unmanaged(i, 7);
                }
                finish();
                Box::new(move |v| v == 6)
            }
            "bit_or" => {
                reset(0);
                let _ = array.batch_bit_or(evens.clone(), bit).spawn();
                for &i in &odds {
                    array.bit_or_unmanaged(i, bit);
                }
                // element 0 gets both paths
                array.bit_or_unmanaged(0, bit);
                finish();
                Box::new(move |v| v == all_bits)
            }
            "bit_and" => {
                reset(all_bits);
                let _ = array.batch_bit_and(evens.clone(), !bit).spawn();
                for &i in &odds {
                    array.bit_and_unmanaged(i, !bit);
                }
                array.bit_and_unmanaged(0, !bit);
                finish();
                Box::new(move |v| v == 0)
            }
            "bit_xor" => {
                reset(0);
                let _ = array.batch_bit_xor(evens.clone(), bit).spawn();
                for &i in &odds {
                    array.bit_xor_unmanaged(i, bit);
                }
                finish();
                Box::new(move |v| (v & all_bits) == all_bits)
            }
            "fetch_add" => {
                reset(0);
                for i in 0..len {
                    let _ = array.blocking_fetch_add(i, 1);
                }
                finish();
                Box::new(move |v| v == p)
            }
            "swap" => {
                reset(0);
                for i in 0..len {
                    let _ = array.blocking_swap(i, (my_pe + 1) as $t);
                }
                finish();
                // every PE's value is a candidate; the order is not defined
                Box::new(move |v| v >= 1 && v <= p)
            }
            "compare_exchange" => {
                reset(0);
                for i in 0..len {
                    // every PE increments every element exactly once through a CAS retry loop
                    loop {
                        let cur = array.blocking_load(i);
                        if array.blocking_compare_exchange(i, cur, cur + 1).is_ok() {
                            break;
                        }
                    }
                }
                finish();
                Box::new(move |v| v == p)
            }
            "load_store" => {
                array.barrier();
                if my_pe == 0 {
                    for i in 0..len {
                        array.blocking_store(i, ((i % 100) as $t) + 1);
                    }
                }
                array.barrier();
                let mut bad = 0usize;
                for i in 0..len {
                    if array.blocking_load(i) != ((i % 100) as $t) + 1 {
                        bad += 1;
                    }
                }
                finish();
                if bad != 0 {
                    println!("PE {my_pe}: network_atomic_ops_test {} FAILED: {bad} wrong loads", $op);
                    std::process::exit(1);
                }
                Box::new(|_| true)
            }
            other => panic!("unsupported op {other}"),
        };

        let mut bad = 0usize;
        for i in 0..len {
            let got = array.blocking_load(i);
            if !valid(got) {
                if bad < 4 {
                    println!("  [{}] index {i}: got {got}", $op);
                }
                bad += 1;
            }
        }
        array.barrier();
        if bad == 0 {
            println!("PE {my_pe}: network_atomic_ops_test {} PASSED", $op);
        } else {
            println!("PE {my_pe}: network_atomic_ops_test {} FAILED: {bad} of {len} elements wrong", $op);
            std::process::exit(1);
        }
    }};
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let op = args[1].clone();
    let dist = args[2].clone();
    let elem = args[3].clone();
    let len = args[4].parse::<usize>().unwrap();
    let dist_type = match dist.as_str() {
        "Block" => Distribution::Block,
        "Cyclic" => Distribution::Cyclic,
        _ => panic!("unsupported dist type"),
    };
    let world = LamellarWorldBuilder::new().build();
    match elem.as_str() {
        "u16" => run!(u16, world, op.as_str(), len, dist_type),
        "u32" => run!(u32, world, op.as_str(), len, dist_type),
        "u64" => run!(u64, world, op.as_str(), len, dist_type),
        "usize" => run!(usize, world, op.as_str(), len, dist_type),
        "i16" => run!(i16, world, op.as_str(), len, dist_type),
        "i32" => run!(i32, world, op.as_str(), len, dist_type),
        "i64" => run!(i64, world, op.as_str(), len, dist_type),
        "isize" => run!(isize, world, op.as_str(), len, dist_type),
        other => panic!("unsupported element type {other}"),
    }
}
